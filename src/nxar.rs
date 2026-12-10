//! NXAR — multi-file archive container for the NexusCompress engine.
//!
//! When the user wants to compress a whole directory, we compress
//! each file independently (so partial extraction is possible and
//! per-file dedup + dict encoding stay optimal) and then concatenate
//! the per-file `.nxr` streams with a small header that records
//! the path + sizes of each entry.
//!
//! ## Container format (v1)
//!
//! ```text
//! offset  size   field
//! ------  ----   -------------------------------------------------------
//! 0       4      magic b"NXAR"     (NEXUS ARchive)
//! 4       1      version = 0x01
//! 5       3      reserved (zero)
//! 8       4      n_files   (u32 LE)
//! 12      …      per-file entries (n_files of them):
//!                  [u16 name_len][name_bytes UTF-8]
//!                  [u64 original_size]
//!                  [u64 compressed_size]
//!                  [u8 × compressed_size]   ← a complete .nxr stream
//! ```
//!
//! Each per-file entry is a self-contained `.nxr` stream produced
//! by `crate::compress`. The container itself is NOT additionally
//! compressed at the NXAR level — the trade-off is: simple
//! per-file extraction vs. a small overhead (~30 bytes/entry)
//! that doesn't amortize into a meaningful win for typical
//! folder sizes (10-1000 files). A future v2 could re-compress
//! the concatenation to gain inter-file dedup.

use crate::codec::{compress, decompress};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const NXAR_MAGIC: &[u8; 4] = b"NXAR";
const NXAR_VERSION: u8 = 0x01;
const NXAR_VERSION_STREAM: u8 = 0x02;
const STREAM_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Per-file entry in the archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntry {
    /// Path relative to the archive root, using '/' separator.
    pub path: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub compress_time_ms: f64,
}

/// Result of compressing a directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryResult {
    /// Absolute path of the directory that was compressed (or
    /// extracted to, in the decompress case).
    pub root: String,
    /// Number of files in the archive.
    pub n_files: u64,
    /// Total size of the original files in bytes.
    pub total_original_size: u64,
    /// Total size of the compressed payload in bytes.
    pub total_compressed_size: u64,
    /// `total_original / total_compressed`. 0.0 if no files.
    pub aggregate_ratio: f64,
    /// Wall-clock time of the operation, in milliseconds.
    pub total_time_ms: f64,
    /// Per-file breakdown.
    pub entries: Vec<ArchiveEntry>,
}

/// Recursively walk a directory and collect all regular files.
/// Symlinks are skipped (we don't follow them to avoid loops and
/// to keep the archive self-contained).
pub fn walk(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let md = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue, // skip unreadable entries
        };
        if md.is_file() {
            out.push(p);
        } else if md.is_dir() {
            let rd = match fs::read_dir(&p) {
                Ok(r) => r,
                Err(_) => continue,
            };
            for e in rd.flatten() {
                stack.push(e.path());
            }
        }
        // symlinks and other types are skipped
    }
    out.sort();
    Ok(out)
}

/// Read a file, returning its bytes. Used by the per-file
/// compression loop. Returns an error if the file can't be read.
pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Compress a directory into an NXAR archive (returned as bytes).
///
/// `root` is the directory the user picked. Each regular file
/// under it is compressed independently with the v4 engine; the
/// per-file `.nxr` streams are concatenated under the NXAR
/// header. Returns aggregate stats and the archive bytes.
///
/// The archive entries use paths relative to `root` (e.g. a
/// file `root/sub/a.txt` is stored as `sub/a.txt`). This is
/// the standard single-folder behavior; `compress_directories`
/// uses leaf-name prefixes for multi-folder archives.
pub fn compress_directory(root: &Path) -> Result<(DirectoryResult, Vec<u8>), String> {
    compress_directory_with_progress(root, |_| {})
}

/// Sprint 5.7.2 hotfix #23.1 — directory compression with a
/// per-file + per-codec-chunk progress callback. The callback is
/// invoked multiple times per file (once per CDC chunk via
/// `crate::codec::compress_with_progress`) AND once at every file
/// boundary (so the UI can show "file N of M: name.ext" as the
/// current_file label).
///
/// `bytes_done` reported to the callback is the cumulative INPUT
/// bytes processed across all files so far — i.e. user-visible work
/// (what the bar should count), not compressed output size.
pub fn compress_directory_with_progress<P>(
    root: &Path,
    mut progress: P,
) -> Result<(DirectoryResult, Vec<u8>), String>
where
    P: FnMut(crate::api::ProgressEvent),
{
    use crate::api::ProgressEvent;
    let files = walk(root).map_err(|e| format!("walk failed: {}", e))?;
    if files.is_empty() {
        return Err("directory is empty (no regular files)".into());
    }

    let total_start = Instant::now();
    let mut entries: Vec<ArchiveEntry> = Vec::with_capacity(files.len());
    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(files.len());
    let mut total_original: u64 = 0;
    let mut total_compressed: u64 = 0;
    let total_input_bytes: u64 = files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
        .sum();

    for (idx, abs) in files.iter().enumerate() {
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(abs)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let bytes = match read_file(abs) {
            Ok(b) => b,
            Err(_e) => {
                entries.push(ArchiveEntry {
                    path: rel.clone(),
                    original_size: 0,
                    compressed_size: 0,
                    compress_time_ms: 0.0,
                });
                payloads.push(Vec::new());
                continue;
            }
        };
        let original_size = bytes.len() as u64;
        let t0 = Instant::now();
        // Per-file pre-event so the UI shows current_file label.
        progress(ProgressEvent {
            phase: "compressing".to_string(),
            current_file: rel.clone(),
            files_done: idx as u64,
            files_total: files.len() as u64,
            bytes_done: total_original,
            bytes_total: total_input_bytes,
            elapsed_ms: 0,
            bytes_per_sec: 0.0,
            eta_ms: 0,
        }.with_estimates(total_start));
        // Use the codec's per-chunk progress variant — same
        // pattern as hotfix #23 for the single-file path.
        let compressed = crate::codec::compress_with_progress(&bytes, |cumulative| {
            // Throttle in-process at 4 KiB granularity to avoid
            // flooding the IPC channel with hundreds of events
            // per file. The Tauri-side throttle (100 ms) further
            // dedupes, so this is mostly defensive.
            progress(ProgressEvent {
                phase: "compressing".to_string(),
                current_file: rel.clone(),
                files_done: idx as u64,
                files_total: files.len() as u64,
                bytes_done: total_original + cumulative,
                bytes_total: total_input_bytes,
                elapsed_ms: 0,
                bytes_per_sec: 0.0,
                eta_ms: 0,
            }.with_estimates(total_start));
        });
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        let compressed_size = compressed.len() as u64;
        total_original += original_size;
        total_compressed += compressed_size;
        entries.push(ArchiveEntry {
            path: rel,
            original_size,
            compressed_size,
            compress_time_ms: dt,
        });
        payloads.push(compressed);
    }

    let archive = serialize_nxar(&entries, &payloads)?;
    let total_time = total_start.elapsed().as_secs_f64() * 1000.0;
    let aggregate_ratio = if total_compressed == 0 {
        0.0
    } else {
        total_original as f64 / total_compressed as f64
    };
    let result = DirectoryResult {
        root: root.to_string_lossy().into_owned(),
        n_files: entries.len() as u64,
        total_original_size: total_original,
        total_compressed_size: total_compressed,
        aggregate_ratio,
        total_time_ms: total_time,
        entries,
    };
    Ok((result, archive))
}

/// Compress multiple directories into a single NXAR archive.
///
/// Each root directory's files are stored under a top-level folder
/// named after the root's leaf name. For example, if the user
/// picks `/path/to/a` and `/path/to/b`, the archive will contain
/// entries like `a/inner/file.txt` and `b/other.txt`. This matches
/// the standard zip/tar convention for multi-folder archives.
///
/// If two roots share the same leaf name (e.g. `/x/foo` and
/// `/y/foo`), the second one's files are stored under `foo__1/`
/// to avoid collision. (This is rare in practice but cheap to
/// handle.)
///
/// An empty input is an error. If any individual root is empty
/// (no regular files), it's skipped silently.
pub fn compress_directories<'a, I>(roots: I) -> Result<(DirectoryResult, Vec<u8>), String>
where
    I: IntoIterator<Item = &'a Path>,
{
    let roots: Vec<&Path> = roots.into_iter().collect();
    if roots.is_empty() {
        return Err("no directories provided".into());
    }

    // Detect leaf-name collisions and disambiguate with __N suffix.
    let mut used_names: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut labels: Vec<String> = Vec::with_capacity(roots.len());
    for root in &roots {
        let leaf = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "folder".to_string());
        let label = match used_names.get(&leaf).copied() {
            None => {
                used_names.insert(leaf.clone(), 0);
                leaf
            }
            Some(_) => {
                let n = used_names.get(&leaf).copied().unwrap() + 1;
                used_names.insert(leaf.clone(), n);
                format!("{}__{}", leaf, n)
            }
        };
        labels.push(label);
    }

    let total_start = Instant::now();
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    let mut payloads: Vec<Vec<u8>> = Vec::new();
    let mut total_original: u64 = 0;
    let mut total_compressed: u64 = 0;
    let mut first_root_str: Option<String> = None;

    for (root, label) in roots.iter().zip(labels.iter()) {
        if first_root_str.is_none() {
            first_root_str = Some(root.to_string_lossy().into_owned());
        }
        let files = match walk(root) {
            Ok(f) => f,
            Err(e) => {
                return Err(format!("walk failed for {}: {}", root.display(), e));
            }
        };
        // Skip empty directories silently (no entry in the archive).
        if files.is_empty() {
            continue;
        }

        for abs in &files {
            // Path inside the archive: <label>/<relative-to-root>
            // (uses '/' separator regardless of host OS).
            let rel = abs
                .strip_prefix(root)
                .unwrap_or(abs)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let archive_path = format!("{}/{}", label, rel);

            let bytes = match read_file(abs) {
                Ok(b) => b,
                Err(_e) => {
                    entries.push(ArchiveEntry {
                        path: archive_path,
                        original_size: 0,
                        compressed_size: 0,
                        compress_time_ms: 0.0,
                    });
                    payloads.push(Vec::new());
                    continue;
                }
            };
            let original_size = bytes.len() as u64;
            let t0 = Instant::now();
            let compressed = compress(&bytes);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let compressed_size = compressed.len() as u64;
            total_original += original_size;
            total_compressed += compressed_size;
            entries.push(ArchiveEntry {
                path: archive_path,
                original_size,
                compressed_size,
                compress_time_ms: dt,
            });
            payloads.push(compressed);
        }
    }

    if entries.is_empty() {
        return Err("all directories are empty (no regular files)".into());
    }

    let archive = serialize_nxar(&entries, &payloads)?;
    let total_time = total_start.elapsed().as_secs_f64() * 1000.0;
    let aggregate_ratio = if total_compressed == 0 {
        0.0
    } else {
        total_original as f64 / total_compressed as f64
    };
    // The "root" field shows the primary directory (or a
    // comma-separated list when there are multiple).
    let root_str = if roots.len() == 1 {
        first_root_str.unwrap_or_default()
    } else {
        roots
            .iter()
            .map(|r| r.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let result = DirectoryResult {
        root: root_str,
        n_files: entries.len() as u64,
        total_original_size: total_original,
        total_compressed_size: total_compressed,
        aggregate_ratio,
        total_time_ms: total_time,
        entries,
    };
    Ok((result, archive))
}

struct SplitVolumeWriter {
    output_base: PathBuf,
    split_bytes: Option<usize>,
    part_idx: usize,
    written_in_part: usize,
    writer: Option<io::BufWriter<fs::File>>,
}

impl SplitVolumeWriter {
    fn new(output_base: &Path, split_mb: Option<usize>) -> io::Result<Self> {
        let split_bytes = split_mb
            .filter(|&mb| mb > 0)
            .map(|mb| mb.saturating_mul(1024 * 1024));
        if let Some(parent) = output_base.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if split_bytes.is_some() {
            let _ = fs::remove_file(output_base);
        }
        let mut sw = Self {
            output_base: output_base.to_path_buf(),
            split_bytes,
            part_idx: 1,
            written_in_part: 0,
            writer: None,
        };
        sw.open_current_part()?;
        Ok(sw)
    }

    fn part_path(&self, idx: usize) -> PathBuf {
        PathBuf::from(format!("{}.{:03}", self.output_base.display(), idx))
    }

    fn open_current_part(&mut self) -> io::Result<()> {
        if let Some(mut prev) = self.writer.take() {
            prev.flush()?;
        }
        let path = if self.split_bytes.is_some() {
            self.part_path(self.part_idx)
        } else {
            self.output_base.clone()
        };
        let file = fs::File::create(path)?;
        self.writer = Some(io::BufWriter::with_capacity(1024 * 1024, file));
        self.written_in_part = 0;
        Ok(())
    }

    fn finish(mut self) -> io::Result<usize> {
        if let Some(mut w) = self.writer.take() {
            w.flush()?;
        }
        if self.split_bytes.is_some() && self.part_idx == 1 {
            let first = self.part_path(1);
            if first.exists() {
                fs::rename(first, &self.output_base)?;
            }
            return Ok(0);
        }
        Ok(if self.split_bytes.is_some() {
            self.part_idx
        } else {
            0
        })
    }
}

impl Write for SplitVolumeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.split_bytes {
            None => {
                let w = self
                    .writer
                    .as_mut()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "writer closed"))?;
                w.write_all(buf)?;
                Ok(buf.len())
            }
            Some(limit) => {
                let mut offset = 0;
                while offset < buf.len() {
                    if self.written_in_part >= limit {
                        self.part_idx += 1;
                        self.open_current_part()?;
                    }
                    let room = limit - self.written_in_part;
                    let take = (buf.len() - offset).min(room);
                    let w = self.writer.as_mut().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "writer closed")
                    })?;
                    w.write_all(&buf[offset..offset + take])?;
                    self.written_in_part += take;
                    offset += take;
                }
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(w) = self.writer.as_mut() {
            w.flush()?;
        }
        Ok(())
    }
}

/// Streaming reader across single or `.001`/`.002`/… split NXAR volumes.
pub struct SplitVolumeReader {
    base: PathBuf,
    split_mode: bool,
    part_idx: usize,
    reader: Option<io::BufReader<fs::File>>,
}

impl SplitVolumeReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let s = path.to_string_lossy();
        let (base, split_mode, start_idx) = if let Some(dot) = s.rfind('.') {
            let ext = &s[dot + 1..];
            if ext.len() == 3 && ext.chars().all(|c| c.is_ascii_digit()) {
                let idx = ext.parse::<usize>().unwrap_or(1).max(1);
                (PathBuf::from(&s[..dot]), true, idx)
            } else {
                let p1 = PathBuf::from(format!("{}.001", s));
                if !path.exists() && p1.exists() {
                    (path.to_path_buf(), true, 1)
                } else {
                    (path.to_path_buf(), false, 1)
                }
            }
        } else {
            let p1 = PathBuf::from(format!("{}.001", s));
            if !path.exists() && p1.exists() {
                (path.to_path_buf(), true, 1)
            } else {
                (path.to_path_buf(), false, 1)
            }
        };

        let first_path = if split_mode {
            PathBuf::from(format!("{}.{:03}", base.to_string_lossy(), start_idx))
        } else {
            base.clone()
        };
        let file = fs::File::open(first_path)?;
        Ok(Self {
            base,
            split_mode,
            part_idx: start_idx,
            reader: Some(io::BufReader::with_capacity(1024 * 1024, file)),
        })
    }
}

impl Read for SplitVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(r) = self.reader.as_mut() else {
                return Ok(0);
            };
            let n = r.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if !self.split_mode {
                self.reader = None;
                return Ok(0);
            }
            self.part_idx += 1;
            let next_path = PathBuf::from(format!("{}.{:03}", self.base.to_string_lossy(), self.part_idx));
            if !next_path.exists() {
                self.reader = None;
                return Ok(0);
            }
            let file = fs::File::open(next_path)?;
            self.reader = Some(io::BufReader::with_capacity(1024 * 1024, file));
        }
    }
}

/// Streaming + multi-threaded NXAR directory compressor.
///
/// Compresses files in bounded parallel batches (using rayon) and streams
/// the NXAR v1 container directly to `output` (or `output.001`, `output.002`, ...
/// when `split_mb` is set). Peak memory stays bounded regardless of total
/// directory size, avoiding OOM on multi-gigabyte games.
pub fn compress_directory_to_path(
    root: &Path,
    output: &Path,
    split_mb: Option<usize>,
) -> Result<(DirectoryResult, usize), String> {
    use rayon::prelude::*;

    let files = walk(root).map_err(|e| format!("walk failed: {}", e))?;
    if files.is_empty() {
        return Err("directory is empty (no regular files)".into());
    }
    if files.len() > u32::MAX as usize {
        return Err("too many files for NXAR v1".into());
    }

    let total_start = Instant::now();
    let mut writer =
        SplitVolumeWriter::new(output, split_mb).map_err(|e| format!("create output: {}", e))?;
    writer
        .write_all(NXAR_MAGIC)
        .map_err(|e| format!("write header: {}", e))?;
    writer
        .write_all(&[NXAR_VERSION_STREAM, 0, 0, 0])
        .map_err(|e| format!("write header: {}", e))?;
    writer
        .write_all(&(files.len() as u32).to_le_bytes())
        .map_err(|e| format!("write header: {}", e))?;

    let mut entries: Vec<ArchiveEntry> = Vec::with_capacity(files.len());
    let mut total_original: u64 = 0;
    let mut total_compressed: u64 = 0;

    // Partition small files (<= STREAM_CHUNK_BYTES) into bounded parallel batches
    // (<= 64 MB or <= 32 files). Large files (> 8 MB) stream in 8 MB chunks with
    // up to 4 chunks in flight so peak RAM stays under ~128 MB regardless of file size.
    const BATCH_MAX_BYTES: u64 = 64 * 1024 * 1024;
    const BATCH_MAX_FILES: usize = 32;
    const MAX_CHUNKS_IN_FLIGHT: usize = 4;
    let mut idx = 0usize;
    while idx < files.len() {
        let first_size = fs::metadata(&files[idx]).map(|m| m.len()).unwrap_or(0);
        if first_size > STREAM_CHUNK_BYTES as u64 {
            let abs = &files[idx];
            idx += 1;
            let rel = abs
                .strip_prefix(root)
                .unwrap_or(abs)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel.len() > u16::MAX as usize {
                return Err(format!("path too long: {}", rel));
            }
            let t0 = Instant::now();
            let name = rel.as_bytes();
            let file = fs::File::open(abs).map_err(|e| format!("open {}: {}", rel, e))?;
            let orig_size = file.metadata().map(|m| m.len()).unwrap_or(0);
            writer
                .write_all(&(name.len() as u16).to_le_bytes())
                .map_err(|e| format!("write entry: {}", e))?;
            writer
                .write_all(name)
                .map_err(|e| format!("write entry: {}", e))?;
            writer
                .write_all(&orig_size.to_le_bytes())
                .map_err(|e| format!("write entry: {}", e))?;

            let mut reader = io::BufReader::with_capacity(1024 * 1024, file);
            let mut file_compressed: u64 = 0;
            loop {
                let mut raw_chunks: Vec<Vec<u8>> = Vec::with_capacity(MAX_CHUNKS_IN_FLIGHT);
                for _ in 0..MAX_CHUNKS_IN_FLIGHT {
                    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
                    let mut filled = 0usize;
                    while filled < STREAM_CHUNK_BYTES {
                        let n = reader
                            .read(&mut buf[filled..])
                            .map_err(|e| format!("read {}: {}", rel, e))?;
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    if filled == 0 {
                        break;
                    }
                    buf.truncate(filled);
                    raw_chunks.push(buf);
                }
                if raw_chunks.is_empty() {
                    break;
                }
                let comp_chunks: Vec<(u32, Vec<u8>)> = raw_chunks
                    .into_par_iter()
                    .map(|raw| {
                        let ulen = raw.len() as u32;
                        let comp = crate::codec::compress(&raw);
                        (ulen, comp)
                    })
                    .collect();
                for (ulen, comp) in comp_chunks {
                    let clen = comp.len() as u32;
                    writer
                        .write_all(&ulen.to_le_bytes())
                        .map_err(|e| format!("write chunk header: {}", e))?;
                    writer
                        .write_all(&clen.to_le_bytes())
                        .map_err(|e| format!("write chunk header: {}", e))?;
                    writer
                        .write_all(&comp)
                        .map_err(|e| format!("write chunk payload: {}", e))?;
                    file_compressed += clen as u64;
                }
            }
            // End-of-file chunk sentinel (uncompressed_len = 0).
            writer
                .write_all(&0u32.to_le_bytes())
                .map_err(|e| format!("write eof sentinel: {}", e))?;

            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            total_original += orig_size;
            total_compressed += file_compressed;
            entries.push(ArchiveEntry {
                path: rel,
                original_size: orig_size,
                compressed_size: file_compressed,
                compress_time_ms: dt,
            });
            continue;
        }

        let mut batch_bytes: u64 = 0;
        let start = idx;
        while idx < files.len() {
            let fsize = fs::metadata(&files[idx]).map(|m| m.len()).unwrap_or(0);
            if fsize > STREAM_CHUNK_BYTES as u64 {
                break;
            }
            if idx > start && (idx - start >= BATCH_MAX_FILES || batch_bytes + fsize > BATCH_MAX_BYTES)
            {
                break;
            }
            batch_bytes = batch_bytes.saturating_add(fsize);
            idx += 1;
        }

        let batch = &files[start..idx];
        let compressed_batch: Vec<Result<(ArchiveEntry, Vec<u8>), String>> = batch
            .par_iter()
            .map(|abs| {
                let rel = abs
                    .strip_prefix(root)
                    .unwrap_or(abs)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if rel.len() > u16::MAX as usize {
                    return Err(format!("path too long: {}", rel));
                }
                let t0 = Instant::now();
                match read_file(abs) {
                    Ok(bytes) => {
                        let original_size = bytes.len() as u64;
                        let compressed = if bytes.is_empty() {
                            Vec::new()
                        } else {
                            crate::codec::compress(&bytes)
                        };
                        drop(bytes);
                        let compressed_size = compressed.len() as u64;
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        Ok((
                            ArchiveEntry {
                                path: rel,
                                original_size,
                                compressed_size,
                                compress_time_ms: dt,
                            },
                            compressed,
                        ))
                    }
                    Err(_) => Ok((
                        ArchiveEntry {
                            path: rel,
                            original_size: 0,
                            compressed_size: 0,
                            compress_time_ms: 0.0,
                        },
                        Vec::new(),
                    )),
                }
            })
            .collect();

        for item in compressed_batch {
            let (entry, payload) = item?;
            let name = entry.path.as_bytes();
            writer
                .write_all(&(name.len() as u16).to_le_bytes())
                .map_err(|e| format!("write entry: {}", e))?;
            writer
                .write_all(name)
                .map_err(|e| format!("write entry: {}", e))?;
            writer
                .write_all(&entry.original_size.to_le_bytes())
                .map_err(|e| format!("write entry: {}", e))?;
            if entry.original_size > 0 {
                let ulen = entry.original_size as u32;
                let clen = payload.len() as u32;
                writer
                    .write_all(&ulen.to_le_bytes())
                    .map_err(|e| format!("write chunk header: {}", e))?;
                writer
                    .write_all(&clen.to_le_bytes())
                    .map_err(|e| format!("write chunk header: {}", e))?;
                writer
                    .write_all(&payload)
                    .map_err(|e| format!("write payload: {}", e))?;
            }
            writer
                .write_all(&0u32.to_le_bytes())
                .map_err(|e| format!("write eof sentinel: {}", e))?;
            total_original += entry.original_size;
            total_compressed += entry.compressed_size;
            entries.push(entry);
        }
    }

    let volume_count = writer
        .finish()
        .map_err(|e| format!("finalize output: {}", e))?;
    let total_time = total_start.elapsed().as_secs_f64() * 1000.0;
    let aggregate_ratio = if total_compressed == 0 {
        0.0
    } else {
        total_original as f64 / total_compressed as f64
    };
    let result = DirectoryResult {
        root: root.to_string_lossy().into_owned(),
        n_files: entries.len() as u64,
        total_original_size: total_original,
        total_compressed_size: total_compressed,
        aggregate_ratio,
        total_time_ms: total_time,
        entries,
    };
    Ok((result, volume_count))
}

/// Decompress an NXAR archive (v1 or streaming v2) from any `Read` stream
/// into `output_dir` with bounded memory.
pub fn decompress_directory_from_reader<R: Read>(
    mut reader: R,
    output_dir: &Path,
) -> Result<DirectoryResult, String> {
    let mut hdr = [0u8; 12];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| format!("read header: {}", e))?;
    if &hdr[0..4] != NXAR_MAGIC {
        return Err("bad magic (not an NXAR archive)".into());
    }
    let version = hdr[4];
    if version != NXAR_VERSION && version != NXAR_VERSION_STREAM {
        return Err(format!("unsupported NXAR version: {}", version));
    }
    let n_files = u32::from_le_bytes(hdr[8..12].try_into().map_err(|_| "bad header")?) as usize;
    fs::create_dir_all(output_dir).map_err(|e| format!("create output dir: {}", e))?;

    let total_start = Instant::now();
    let mut total_original: u64 = 0;
    let mut total_compressed: u64 = 0;
    let mut out_entries: Vec<ArchiveEntry> = Vec::with_capacity(n_files);

    for _ in 0..n_files {
        let mut len_buf = [0u8; 2];
        reader
            .read_exact(&mut len_buf)
            .map_err(|e| format!("read name len: {}", e))?;
        let name_len = u16::from_le_bytes(len_buf) as usize;
        let mut name_bytes = vec![0u8; name_len];
        reader
            .read_exact(&mut name_bytes)
            .map_err(|e| format!("read name: {}", e))?;
        let rel_path = String::from_utf8(name_bytes).map_err(|_| "non-utf8 name")?;

        let mut u64_buf = [0u8; 8];
        reader
            .read_exact(&mut u64_buf)
            .map_err(|e| format!("read original_size: {}", e))?;
        let original_size = u64::from_le_bytes(u64_buf);

        let out_path = output_dir.join(&rel_path);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create parent for {}: {}", rel_path, e))?;
        }

        let t0 = Instant::now();
        let entry_compressed: u64;
        if version == NXAR_VERSION {
            reader
                .read_exact(&mut u64_buf)
                .map_err(|e| format!("read compressed_size: {}", e))?;
            let compressed_size = u64::from_le_bytes(u64_buf);
            entry_compressed = compressed_size;
            if compressed_size == 0 && original_size == 0 {
                out_entries.push(ArchiveEntry {
                    path: rel_path,
                    original_size: 0,
                    compressed_size: 0,
                    compress_time_ms: 0.0,
                });
                continue;
            }
            let mut payload = vec![0u8; compressed_size as usize];
            reader
                .read_exact(&mut payload)
                .map_err(|e| format!("read payload {}: {}", rel_path, e))?;
            let bytes =
                decompress(&payload).map_err(|e| format!("decompress {} failed: {}", rel_path, e))?;
            if bytes.len() as u64 != original_size {
                return Err(format!(
                    "size mismatch for {}: expected {} got {}",
                    rel_path,
                    original_size,
                    bytes.len()
                ));
            }
            fs::write(&out_path, &bytes).map_err(|e| format!("write {}: {}", rel_path, e))?;
        } else {
            let file =
                fs::File::create(&out_path).map_err(|e| format!("create {}: {}", rel_path, e))?;
            let mut writer = io::BufWriter::with_capacity(1024 * 1024, file);
            let mut written: u64 = 0;
            let mut comp_sum: u64 = 0;
            let mut u32_buf = [0u8; 4];
            loop {
                reader
                    .read_exact(&mut u32_buf)
                    .map_err(|e| format!("read chunk len for {}: {}", rel_path, e))?;
                let ulen = u32::from_le_bytes(u32_buf);
                if ulen == 0 {
                    break;
                }
                reader
                    .read_exact(&mut u32_buf)
                    .map_err(|e| format!("read comp len for {}: {}", rel_path, e))?;
                let clen = u32::from_le_bytes(u32_buf);
                let mut payload = vec![0u8; clen as usize];
                reader
                    .read_exact(&mut payload)
                    .map_err(|e| format!("read chunk payload for {}: {}", rel_path, e))?;
                let bytes = decompress(&payload)
                    .map_err(|e| format!("decompress {} chunk failed: {}", rel_path, e))?;
                if bytes.len() as u32 != ulen {
                    return Err(format!(
                        "chunk size mismatch for {}: expected {} got {}",
                        rel_path,
                        ulen,
                        bytes.len()
                    ));
                }
                writer
                    .write_all(&bytes)
                    .map_err(|e| format!("write {}: {}", rel_path, e))?;
                written += bytes.len() as u64;
                comp_sum += clen as u64;
            }
            writer
                .flush()
                .map_err(|e| format!("flush {}: {}", rel_path, e))?;
            if written != original_size {
                return Err(format!(
                    "size mismatch for {}: expected {} got {}",
                    rel_path, original_size, written
                ));
            }
            entry_compressed = comp_sum;
        }

        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        total_original += original_size;
        total_compressed += entry_compressed;
        out_entries.push(ArchiveEntry {
            path: rel_path,
            original_size,
            compressed_size: entry_compressed,
            compress_time_ms: dt,
        });
    }

    let total_time = total_start.elapsed().as_secs_f64() * 1000.0;
    let aggregate_ratio = if total_compressed == 0 {
        0.0
    } else {
        total_original as f64 / total_compressed as f64
    };
    Ok(DirectoryResult {
        root: output_dir.to_string_lossy().into_owned(),
        n_files: out_entries.len() as u64,
        total_original_size: total_original,
        total_compressed_size: total_compressed,
        aggregate_ratio,
        total_time_ms: total_time,
        entries: out_entries,
    })
}

/// Decompress an NXAR archive (single file or `.001` split set) from disk
/// using bounded-memory streaming I/O.
pub fn decompress_directory_from_path(
    archive_path: &Path,
    output_dir: &Path,
) -> Result<DirectoryResult, String> {
    let reader =
        SplitVolumeReader::open(archive_path).map_err(|e| format!("open archive: {}", e))?;
    decompress_directory_from_reader(reader, output_dir)
}

/// Decompress an NXAR archive from an in-memory buffer into `output_dir`.
pub fn decompress_directory(archive: &[u8], output_dir: &Path) -> Result<DirectoryResult, String> {
    decompress_directory_from_reader(io::Cursor::new(archive), output_dir)
}

/// Serialize the (entries, payloads) into NXAR bytes.
fn serialize_nxar(entries: &[ArchiveEntry], payloads: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.write_all(NXAR_MAGIC).map_err(|e| e.to_string())?;
    out.write_all(&[NXAR_VERSION]).map_err(|e| e.to_string())?;
    out.write_all(&[0u8; 3]).map_err(|e| e.to_string())?; // reserved
    out.write_all(&(entries.len() as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    for (e, p) in entries.iter().zip(payloads.iter()) {
        let name = e.path.as_bytes();
        if name.len() > u16::MAX as usize {
            return Err(format!("path too long: {}", e.path));
        }
        out.write_all(&(name.len() as u16).to_le_bytes())
            .map_err(|e| e.to_string())?;
        out.write_all(name).map_err(|e| e.to_string())?;
        out.write_all(&e.original_size.to_le_bytes())
            .map_err(|e| e.to_string())?;
        out.write_all(&e.compressed_size.to_le_bytes())
            .map_err(|e| e.to_string())?;
        out.write_all(p).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Peek at an NXAR archive's manifest without loading the
/// per-file payloads. Returns the entry list (path, sizes)
/// parsed from the header. The payload bytes are NOT copied —
/// this is the cheap "show me what's inside" call that the UI
/// uses to populate the archive contents preview before the
/// user commits to extracting.
pub fn peek_archive(archive: &[u8]) -> Result<Vec<ArchiveEntry>, String> {
    if archive.len() < 12 {
        return Err("archive too short".into());
    }
    if &archive[0..4] != NXAR_MAGIC {
        return Err("bad magic (not an NXAR archive)".into());
    }
    if archive[4] != NXAR_VERSION {
        return Err(format!("unsupported NXAR version: {}", archive[4]));
    }
    let n_files = u32::from_le_bytes(archive[8..12].try_into().map_err(|_| "bad header")?) as usize;
    let mut entries = Vec::with_capacity(n_files);
    let mut cursor = 12usize;
    for _ in 0..n_files {
        if cursor + 2 + 8 + 8 > archive.len() {
            return Err("truncated entry header".into());
        }
        let name_len = u16::from_le_bytes(
            archive[cursor..cursor + 2]
                .try_into()
                .map_err(|_| "bad name len")?,
        ) as usize;
        cursor += 2;
        if cursor + name_len + 16 > archive.len() {
            return Err("truncated name".into());
        }
        let name = String::from_utf8(archive[cursor..cursor + name_len].to_vec())
            .map_err(|_| "non-utf8 name")?;
        cursor += name_len;
        let original_size = u64::from_le_bytes(
            archive[cursor..cursor + 8]
                .try_into()
                .map_err(|_| "bad original_size")?,
        );
        cursor += 8;
        let compressed_size = u64::from_le_bytes(
            archive[cursor..cursor + 8]
                .try_into()
                .map_err(|_| "bad compressed_size")?,
        );
        cursor += 8;
        let end = cursor
            .checked_add(compressed_size as usize)
            .ok_or("compressed_size overflow")?;
        if end > archive.len() {
            return Err("truncated payload".into());
        }
        cursor = end; // skip the payload without copying
        entries.push(ArchiveEntry {
            path: name,
            original_size,
            compressed_size,
            compress_time_ms: 0.0,
        });
    }
    Ok(entries)
}

/// Read a file from disk and peek at its NXAR manifest. This is the
/// fast path used by the UI when the user picks a .nxar via the
/// Tauri dialog (which returns a path) instead of the HTML5 file
/// input (which returns bytes and forces a slow IPC transfer).
pub fn peek_archive_file(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read failed: {}", e))?;
    peek_archive(&bytes)
}

/// Read a file from disk, peek the manifest, and (if `extract_to`
/// is Some) extract to that directory. Combines peek + extract
/// into a single disk-side operation so the entire archive bytes
/// never cross the IPC boundary.
pub fn peek_and_extract_file(
    path: &Path,
    extract_to: Option<&Path>,
) -> Result<(Vec<ArchiveEntry>, Option<DirectoryResult>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read failed: {}", e))?;
    let entries = peek_archive(&bytes)?;
    let result = match extract_to {
        Some(out) => Some(decompress_directory(&bytes, out)?),
        None => None,
    };
    Ok((entries, result))
}

/// Deserialize NXAR bytes into (entries, payloads).
pub fn deserialize_nxar(archive: &[u8]) -> Result<(Vec<ArchiveEntry>, Vec<Vec<u8>>), String> {
    if archive.len() < 12 {
        return Err("archive too short".into());
    }
    if &archive[0..4] != NXAR_MAGIC {
        return Err("bad magic (not an NXAR archive)".into());
    }
    if archive[4] != NXAR_VERSION {
        return Err(format!("unsupported NXAR version: {}", archive[4]));
    }
    let n_files = u32::from_le_bytes(archive[8..12].try_into().map_err(|_| "bad header")?) as usize;
    let mut entries = Vec::with_capacity(n_files);
    let mut payloads = Vec::with_capacity(n_files);
    let mut cursor = 12usize;
    for _ in 0..n_files {
        if cursor + 2 + 8 + 8 > archive.len() {
            return Err("truncated entry header".into());
        }
        let name_len = u16::from_le_bytes(
            archive[cursor..cursor + 2]
                .try_into()
                .map_err(|_| "bad name len")?,
        ) as usize;
        cursor += 2;
        if cursor + name_len + 16 > archive.len() {
            return Err("truncated name".into());
        }
        let name = String::from_utf8(archive[cursor..cursor + name_len].to_vec())
            .map_err(|_| "non-utf8 name")?;
        cursor += name_len;
        let original_size = u64::from_le_bytes(
            archive[cursor..cursor + 8]
                .try_into()
                .map_err(|_| "bad original_size")?,
        );
        cursor += 8;
        let compressed_size = u64::from_le_bytes(
            archive[cursor..cursor + 8]
                .try_into()
                .map_err(|_| "bad compressed_size")?,
        );
        cursor += 8;
        let end = cursor
            .checked_add(compressed_size as usize)
            .ok_or("compressed_size overflow")?;
        if end > archive.len() {
            return Err("truncated payload".into());
        }
        let payload = archive[cursor..end].to_vec();
        cursor = end;
        entries.push(ArchiveEntry {
            path: name,
            original_size,
            compressed_size,
            compress_time_ms: 0.0, // not stored in the archive
        });
        payloads.push(payload);
    }
    Ok((entries, payloads))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_temp_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        // Small file
        let mut f = std::fs::File::create(dir.path().join("a.txt")).unwrap();
        f.write_all(b"the quick brown fox jumps over the lazy dog. ")
            .unwrap();
        // Medium file
        let mut f = std::fs::File::create(dir.path().join("b.txt")).unwrap();
        for _ in 0..200 {
            f.write_all(b"the quick brown fox jumps over the lazy dog. ")
                .unwrap();
        }
        // Subdir with a file
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let mut f = std::fs::File::create(dir.path().join("sub/c.txt")).unwrap();
        f.write_all(b"another file in a subdir").unwrap();
        dir
    }

    #[test]
    fn walk_finds_all_files() {
        let dir = make_temp_tree();
        let files = walk(dir.path()).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(names.contains(&"a.txt".to_string()));
        assert!(names.contains(&"b.txt".to_string()));
        assert!(names.contains(&format!("sub{}c.txt", std::path::MAIN_SEPARATOR)));
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn roundtrip_nxar() {
        let dir = make_temp_tree();
        let (result, archive) = compress_directory(dir.path()).unwrap();
        assert_eq!(result.n_files, 3);
        assert!(result.total_original_size > 0);
        assert!(result.total_compressed_size > 0);
        assert!(result.aggregate_ratio > 1.0, "should compress");
        assert_eq!(archive[0..4], *b"NXAR");

        // Decompress into a new dir and verify byte equality.
        let out_dir = tempfile::tempdir().unwrap();
        let dec = decompress_directory(&archive, out_dir.path()).unwrap();
        assert_eq!(dec.n_files, 3);
        assert_eq!(
            dec.total_original_size, result.total_original_size,
            "total_original mismatch after roundtrip"
        );
        // Each file recovered identically.
        for e in &result.entries {
            let orig_bytes = std::fs::read(dir.path().join(&e.path)).unwrap();
            let recovered_bytes = std::fs::read(out_dir.path().join(&e.path)).unwrap();
            assert_eq!(orig_bytes, recovered_bytes, "file {} differs", e.path);
        }
    }

    #[test]
    fn roundtrip_nxar_empty_dir_errors() {
        let dir = tempfile::tempdir().unwrap();
        let r = compress_directory(dir.path());
        assert!(r.is_err());
    }

    #[test]
    fn peek_matches_full_roundtrip() {
        let dir = make_temp_tree();
        let (_result, archive) = compress_directory(dir.path()).unwrap();
        let peeked = peek_archive(&archive).unwrap();
        assert_eq!(peeked.len(), 3);
        for p in &peeked {
            assert!(p.original_size > 0 || p.path.contains("missing"));
            assert!(!p.path.is_empty());
        }
    }

    #[test]
    fn peek_rejects_bad_magic() {
        let bogus = b"JUNK\x01\x00\x00\x00\x00\x00\x00\x00";
        let r = peek_archive(bogus);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("magic"));
    }

    #[test]
    fn deserialize_rejects_bad_magic() {
        let bogus = b"JUNK\x01\x00\x00\x00\x00\x00\x00\x00";
        let r = deserialize_nxar(bogus);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("magic"));
    }

    #[test]
    fn roundtrip_multi_folder() {
        // Build two temp directories with different leaf names,
        // compress them together, and verify both root labels
        // appear in the archive and the files roundtrip.
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let p1_a = dir1.path().join("a.txt");
        let p1_b = dir1.path().join("sub").join("b.txt");
        let p2_a = dir2.path().join("c.txt");
        std::fs::create_dir_all(p1_b.parent().unwrap()).unwrap();
        std::fs::write(&p1_a, b"first dir file A").unwrap();
        std::fs::write(&p1_b, b"first dir file B in sub").unwrap();
        std::fs::write(&p2_a, b"second dir file").unwrap();

        let (result, archive) = compress_directories([dir1.path(), dir2.path()]).unwrap();
        // The first tempdir is something like /tmp/.tmpABC; the
        // leaf name is randomly generated. We check that the
        // paths start with the leaf names of the two tempdirs.
        let leaf1 = dir1
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let leaf2 = dir2
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let paths: Vec<&str> = result.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths
                .iter()
                .any(|p| p.starts_with(&leaf1) && p.ends_with("a.txt")),
            "missing leaf1/a.txt in {:?}",
            paths
        );
        assert!(
            paths
                .iter()
                .any(|p| p.starts_with(&leaf1) && p.ends_with("sub/b.txt")),
            "missing leaf1/sub/b.txt in {:?}",
            paths
        );
        assert!(
            paths
                .iter()
                .any(|p| p.starts_with(&leaf2) && p.ends_with("c.txt")),
            "missing leaf2/c.txt in {:?}",
            paths
        );
        assert_eq!(result.n_files, 3);

        // Extract and verify content matches.
        let out_dir = tempfile::tempdir().unwrap();
        let extracted = decompress_directory(&archive, out_dir.path()).unwrap();
        assert_eq!(extracted.n_files, 3);
        for e in &extracted.entries {
            let recovered = std::fs::read(out_dir.path().join(&e.path)).unwrap();
            // Compare with the original at the matching source path.
            // We re-derive the source path from the archive path.
            let (leaf, rel) = e.path.split_once('/').unwrap();
            let src = if leaf == leaf1 {
                if rel == "a.txt" {
                    p1_a.clone()
                } else if rel == "sub/b.txt" {
                    p1_b.clone()
                } else {
                    panic!("unexpected rel {}", rel);
                }
            } else if leaf == leaf2 {
                assert_eq!(rel, "c.txt");
                p2_a.clone()
            } else {
                panic!("unknown leaf {}", leaf);
            };
            let orig = std::fs::read(&src).unwrap();
            assert_eq!(recovered, orig, "mismatch for {}", e.path);
        }
    }

    #[test]
    fn roundtrip_multi_folder_handles_collision() {
        // Two roots with the same leaf name "data" but different
        // parent dirs. The first gets the bare name, the second
        // is disambiguated as "data__1".
        let base1 = tempfile::tempdir().unwrap();
        let base2 = tempfile::tempdir().unwrap();
        let a = base1.path().join("data");
        let b = base2.path().join("data");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(a.join("a.txt"), b"a").unwrap();
        std::fs::write(b.join("b.txt"), b"b").unwrap();

        let (result, _archive) = compress_directories([a.as_path(), b.as_path()]).unwrap();
        let paths: Vec<&str> = result.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths
                .iter()
                .any(|p| p.starts_with("data/") && p.ends_with("a.txt")),
            "missing data/a.txt in {:?}",
            paths
        );
        assert!(
            paths
                .iter()
                .any(|p| p.starts_with("data__1/") && p.ends_with("b.txt")),
            "missing data__1/b.txt in {:?}",
            paths
        );
    }

    #[test]
    fn streaming_split_directory_roundtrips() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();

        let payload_a = vec![b'A'; 700 * 1024];
        let payload_b = b"hello streaming nxar world\n".repeat(4000);
        std::fs::write(src.path().join("a.bin"), &payload_a).unwrap();
        std::fs::create_dir_all(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/b.txt"), &payload_b).unwrap();

        let out_base = out_dir.path().join("game.nxar");
        // 1 MB split -> forces 1 or more volumes or clean rename on single volume.
        let (res, _vols) = compress_directory_to_path(src.path(), &out_base, Some(1)).unwrap();
        assert_eq!(res.n_files, 2);

        let part1 = out_dir.path().join("game.nxar.001");
        let combined = if part1.exists() {
            let mut buf = Vec::new();
            let mut idx = 1usize;
            loop {
                let p = out_dir.path().join(format!("game.nxar.{:03}", idx));
                if !p.exists() {
                    break;
                }
                buf.extend_from_slice(&std::fs::read(&p).unwrap());
                idx += 1;
            }
            buf
        } else {
            std::fs::read(&out_base).unwrap()
        };

        let dec = decompress_directory(&combined, dst.path()).unwrap();
        assert_eq!(dec.n_files, 2);
        assert_eq!(std::fs::read(dst.path().join("a.bin")).unwrap(), payload_a);
        assert_eq!(
            std::fs::read(dst.path().join("sub/b.txt")).unwrap(),
            payload_b
        );
    }

    #[test]
    fn streaming_v2_multi_chunk_roundtrips() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();

        // > 8 MB (STREAM_CHUNK_BYTES) to force multi-chunk v2 streaming compression.
        let mut big = vec![0u8; 9 * 1024 * 1024 + 123];
        for (i, b) in big.iter_mut().enumerate() {
            *b = ((i * 31) % 251) as u8;
        }
        std::fs::write(src.path().join("big.pak"), &big).unwrap();
        std::fs::write(src.path().join("empty.txt"), b"").unwrap();

        let out_base = out_dir.path().join("big.nxs6");
        let (res, _vols) = compress_directory_to_path(src.path(), &out_base, Some(2)).unwrap();
        assert_eq!(res.n_files, 2);

        let part1 = out_dir.path().join("big.nxs6.001");
        let open_target = if part1.exists() { part1 } else { out_base };
        let dec = decompress_directory_from_path(&open_target, dst.path()).unwrap();
        assert_eq!(dec.n_files, 2);
        assert_eq!(std::fs::read(dst.path().join("big.pak")).unwrap(), big);
        assert_eq!(std::fs::read(dst.path().join("empty.txt")).unwrap(), b"");
    }
}
