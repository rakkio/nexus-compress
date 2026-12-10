//! nexus CLI — `nexus c FILE` / `nexus d FILE`.
//!
//! Usage:
//!   nexus c <input> <output>           # compress a file
//!   nexus c --backend v5 --minify <in> <out>  # v5 LZMA + minify pre-filter
//!   nexus c --password P --recovery low <in> <out>  # v4 + AES-256-GCM + RS (NXE/NXR)
//!   nexus c <dir>  <output.nxar>        # compress a directory
//!   nexus d <input.nexus|nxar|nxe|nxr> <output>
//!   nexus bench                          # run corpus benchmark
//!   nexus profile <input> [output]       # compress + print per-file profile stats
//!
//! Compression backends (v4 default, v5 = LZMA via xz2, v6 = v5 + smart preprocessor):
//!   v4          — multi-stream LZ77 + rANS + dict codec (default)
//!   v5          — LZMA level 6 (balanced, fast)
//!   v5-min      — LZMA level 6 + minify pre-filter
//!   v5-extreme  — LZMA level 9 (max ratio)
//!   v6          — LZMA + swc AST minify (for .js/.ts/.tsx/.jsx) OR conservative minify
//!   v6-extreme  — same as v6 but LZMA level 9
//!
//! Encrypted + recovery (Sprint 5.7.2):
//!   --password P     enable AES-256-GCM encryption; output magic = NXE\0
//!                    or NXR\0 (if --recovery is also set)
//!   --recovery LVL   parity budget: off (default if --password set means
//!                    no parity → just encryption) | low (10%) | high (25%)
//!                    Default if --password is set WITHOUT --recovery:
//                    "low" (10% recovery — matches the design doc's
//                    "recovery on by default" choice).

use std::env;
use std::fs;
use std::path::Path;

use nexus_compress::encrypted::{
    compress_encrypted, decompress_encrypted, EncryptOptions, RecoveryLevel,
};
use nexus_compress::engine;
use nexus_compress::crypto::KdfPreset;

fn print_help() {
    eprintln!("nexus CLI — NexusCompress v4 + v5 LZMA + v6 AST-aware + v6-solid + NXE/NXR encrypted");
    eprintln!();
    eprintln!("USAGE:");
    eprintln!("    nexus pack [OPTIONS] <input> [-o <output.nxs>]");
    eprintln!("    nexus unpack <archive.nxs> [-o <output>]");
    eprintln!("    nexus verify <archive.nxs>");
    eprintln!("    nexus info <archive.nxs>");
    eprintln!("    nexus c [OPTIONS] <input> <output>");
    eprintln!("    nexus d [OPTIONS] <input> <output>");
    eprintln!("    nexus bench");
    eprintln!();
    eprintln!("OPTIONS:");
    eprintln!("    --backend NAME  v4 | v5 | v5-min | v5-extreme | v6 | v6-extreme");
    eprintln!("                    (default: v4). Ignored if --password is set (encrypted");
    eprintln!("                    path always uses v4 + AES-256-GCM).");
    eprintln!("    --minify        apply the conservative minify pre-filter (v5-min)");
    eprintln!("    --solid         directory: build a SOLID v6 archive (NXS6, LOSSY)");
    eprintln!("                    cross-file LZMA dictionary, max ratio on source code");
    eprintln!("    --level N       LZMA level 0..9 (default 6, used by --solid and v5/v6)");
    eprintln!("    --password P    encrypt with AES-256-GCM (Sprint 5.7.2). Argon2id KDF");
    eprintln!("                    with the Interactive preset (~100 ms on a modern desktop).");
    eprintln!("                    Output magic: NXE\\0 (no recovery) or NXR\\0 (with recovery).");
    eprintln!("    --recovery LVL  parity budget: off | low (10%) | high (25%). Default if");
    eprintln!("                    --password is set without --recovery: low. 7z-style UX.");
    eprintln!("    -h, --help      show this help");
    eprintln!();
    eprintln!("EXAMPLES:");
    eprintln!("    nexus c big.txt out.nxs              # default v4");
    eprintln!("    nexus c --backend v5 code.js out.lz   # LZMA balanced");
    eprintln!("    nexus c --backend v5-min src out.lz  # LZMA + minify (lossless)");
    eprintln!("    nexus c --backend v6 app.tsx out.lz  # LZMA + swc AST minify (lossy)");
    eprintln!("    nexus c --backend v6-extreme code.js out.lz  # LZMA -9 + swc");
    eprintln!("    nexus c --solid src/ out.nxs6        # SOLID v6 (lossy, max ratio)");
    eprintln!("    nexus c --solid --level 9 src/ out.nxs6  # SOLID v6, LZMA -9");
    eprintln!("    nexus c --password hunter2 out.nxe secret.txt  # encrypted only (NXE)");
    eprintln!("    nexus c --password hunter2 --recovery high big.iso out.nxr  # + RS");
    eprintln!("    nexus d out.nxs6 out_dir/            # auto-detect NXS6 / NXAR / v5");
    eprintln!("    nexus d --password hunter2 out.nxr out_dir/  # decrypt NXR with recovery");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_help();
        std::process::exit(2);
    }
    let mut iter = args.iter().skip(1);
    let mut backend: Option<String> = None;
    let mut minify = false;
    let mut solid = false;
    let mut lzma_level: Option<u32> = None;
    let mut password: Option<String> = None;
    let mut recovery: Option<String> = None;
    let mut split_mb: Option<usize> = None;
    let mut out_opt: Option<String> = None;
    let mut threads_opt: Option<usize> = None;
    let mut profile_opt: Option<String> = None;
    let mut show_stats = false;
    let mut no_apk_unpack = false;
    let mut positional: Vec<String> = Vec::new();
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--backend" => {
                backend = iter.next().cloned();
            }
            "--minify" => {
                minify = true;
            }
            "--solid" => {
                solid = true;
            }
            "--level" | "-l" => {
                lzma_level = iter.next().and_then(|s| s.parse().ok());
            }
            "--output" | "-o" => {
                out_opt = iter.next().cloned();
            }
            "--threads" | "-t" => {
                threads_opt = iter.next().and_then(|s| s.parse().ok());
            }
            "--profile" => {
                profile_opt = iter.next().cloned();
            }
            "--stats" => {
                show_stats = true;
            }
            "--no-apk-unpack" => {
                no_apk_unpack = true;
            }
            "--password" => {
                password = iter.next().cloned();
            }
            "--recovery" => {
                recovery = iter.next().cloned();
            }
            "--split" | "--volume" => {
                split_mb = iter.next().and_then(|s| s.parse().ok());
            }
            "-h" | "--help" => {
                print_help();
                return;
            }
            other if other.starts_with("--") => {
                eprintln!("unknown option: {}", other);
                std::process::exit(2);
            }
            other => {
                positional.push(other.to_string());
            }
        }
    }
    if positional.is_empty() {
        print_help();
        std::process::exit(2);
    }
    let sub = positional[0].as_str();
    match sub {
        "pack" => {
            if positional.len() < 2 {
                eprintln!("usage: nexus pack <input> [-o <output.nxs>] [--level N] [--threads N]");
                std::process::exit(2);
            }
            let input = Path::new(&positional[1]);
            let output_path = out_opt
                .as_deref()
                .map(Path::new)
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| input.with_extension("nxs"));
            let level = lzma_level.unwrap_or(6);
            let prof = nexus_compress::nx6r::PackProfile::from_str_lossy(
                profile_opt.as_deref().unwrap_or("archive"),
            );
            let t0 = std::time::Instant::now();
            match nexus_compress::nx6r::pack_nx6r_with_profile(
                input,
                &output_path,
                level,
                !no_apk_unpack,
                threads_opt,
                prof,
            ) {
                Ok(stats) => {
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let saved_pct = if stats.raw_total_bytes > 0 {
                        (stats.raw_total_bytes.saturating_sub(stats.out_bytes)) as f64
                            / stats.raw_total_bytes as f64
                            * 100.0
                    } else {
                        0.0
                    };
                    eprintln!(
                        "OK: {} ({} B -> {} B | ahorro {:.2}% | {:.0} ms | sha256={}...)",
                        output_path.display(),
                        stats.raw_total_bytes,
                        stats.out_bytes,
                        saved_pct,
                        ms,
                        &stats.sha256_hex[..12]
                    );
                    if show_stats {
                        let ga_pct = stats.group_a_comp as f64 / stats.compressible_bytes.max(1) as f64 * 100.0;
                        let gb_pct = stats.group_b_comp as f64 / stats.incompressible_bytes.max(1) as f64 * 100.0;
                        eprintln!(
                            "--- STATS (profile={:?}, preset={}, chunks={}) ---",
                            stats.profile,
                            stats.preset,
                            stats.chunks.len()
                        );
                        eprintln!(
                            "Grupo A (solido):    {} B -> {} B ({:.2}%)",
                            stats.compressible_bytes, stats.group_a_comp, ga_pct
                        );
                        eprintln!(
                            "Grupo B (fast-path): {} B -> {} B ({:.2}%)",
                            stats.incompressible_bytes, stats.group_b_comp, gb_pct
                        );
                        for c in &stats.chunks {
                            let cpct = c.compressed_bytes as f64 / c.raw_bytes.max(1) as f64 * 100.0;
                            eprintln!(
                                "  Chunk {} [{} p={}]: {} entries | {} B -> {} B ({:.2}%)",
                                c.chunk_id, c.role, c.preset, c.entries, c.raw_bytes, c.compressed_bytes, cpct
                            );
                        }
                        eprintln!("Top 10 entradas mas grandes (raw):");
                        for (name, sz) in &stats.top_entries {
                            eprintln!("  {:>12} B  {}", sz, name);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    std::process::exit(1);
                }
            }
        }
        "unpack" => {
            if positional.len() < 2 {
                eprintln!("usage: nexus unpack <archive.nxs> [-o <output>]");
                std::process::exit(2);
            }
            let archive = Path::new(&positional[1]);
            let out = out_opt
                .as_deref()
                .map(Path::new)
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| archive.with_extension(""));
            match nexus_compress::nx6r::unpack_nx6r(archive, &out) {
                Ok(files) => eprintln!("OK: {} file(s) extracted to {}", files.len(), out.display()),
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    std::process::exit(1);
                }
            }
        }
        "verify" => {
            if positional.len() < 2 {
                eprintln!("usage: nexus verify <archive.nxs>");
                std::process::exit(2);
            }
            let archive = Path::new(&positional[1]);
            match nexus_compress::nx6r::verify_nx6r(archive) {
                Ok(n) => eprintln!("OK: {} verified ({} entries SHA-256 valid)", archive.display(), n),
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    std::process::exit(1);
                }
            }
        }
        "info" => {
            if positional.len() < 2 {
                eprintln!("usage: nexus info <archive.nxs>");
                std::process::exit(2);
            }
            let archive = Path::new(&positional[1]);
            match nexus_compress::nx6r::read_info(archive) {
                Ok(info) => {
                    println!("File:        {}", archive.display());
                    println!("Format:      NXS v2 (version={}, extensions={})", info.version, info.n_extensions);
                    println!("NXS Size:    {} B", info.file_size);
                    println!("Raw Size:    {} B", info.raw_total_bytes);
                    println!("TOC Entries: {} | SHA-256: {}", info.toc_entries.len(), info.sha256_map.len());
                    println!("XZ Chunks:   {}", info.chunks.len().max(1));
                    if !info.apk_manifests.is_empty() {
                        let names: Vec<_> = info.apk_manifests.iter().map(|m| m.apk_name.as_str()).collect();
                        println!("APKs:        {}", names.join(", "));
                    }
                }
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    std::process::exit(1);
                }
            }
        }
        "c" | "compress" => {
            if positional.len() < 3 {
                eprintln!("usage: nexus c [OPTIONS] <input> <output>");
                std::process::exit(2);
            }
            let input = Path::new(&positional[1]);
            let output = &positional[2];
            let backend_name = backend.as_deref().unwrap_or("v4");
            if input.is_dir() {
                if solid {
                    // SOLID v6 archive: NXS6 magic, single LZMA
                    // stream over the entire preprocessed corpus.
                    // LOSSY — decompress returns minified files.
                    let level = lzma_level
                        .or_else(|| {
                            if backend.as_deref() == Some("v6-extreme") {
                                Some(9)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(6);
                    let t0 = std::time::Instant::now();
                    let (n_files, original_total, archive_len) =
                        nexus_compress::solid_archive::compress_dir_streaming(
                            input,
                            level,
                            Path::new(output),
                            split_mb,
                        )
                        .expect("solid compress");
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let ratio = original_total as f64 / archive_len.max(1) as f64;
                    eprintln!(
                        "{} -> {} (SOLID v6 LZMA {}, {:.2}x, {} files, {} bytes -> {} bytes, {:.0} ms)",
                        positional[1],
                        output,
                        level,
                        ratio,
                        n_files,
                        original_total,
                        archive_len,
                        ms,
                    );
                } else {
                    // Per-file NXAR archive (lossless v4, streaming + parallel).
                    if backend.is_some() {
                        eprintln!("warn: --backend is ignored for directory compression (NXAR uses v4 per-file)");
                    }
                    let (result, volumes) = nexus_compress::nxar::compress_directory_to_path(
                        input,
                        Path::new(output),
                        split_mb,
                    )
                    .expect("compress directory");
                    if volumes > 1 {
                        eprintln!(
                            "split into {} volume(s) ({} MB each max)",
                            volumes,
                            split_mb.unwrap_or(0)
                        );
                    }
                    eprintln!(
                        "{} -> {} ({:.2}x), {} files, {} bytes -> {} bytes ({:.0} ms)",
                        positional[1],
                        output,
                        result.aggregate_ratio,
                        result.n_files,
                        result.total_original_size,
                        result.total_compressed_size,
                        result.total_time_ms
                    );
                }
            } else {
                let bytes = fs::read(input).expect("read input");
                // ── Encrypted path (Sprint 5.7.2) ────────────
                //
                // If `--password` is set, route through
                // `encrypted::compress_encrypted` which wraps
                // the v4 codec (multi-stream LZ77+rANS) with
                // AES-256-GCM per shard + optional Reed-Solomon
                // parity shards. Output magic becomes
                // NXE\0 (no recovery) or NXR\0 (with recovery).
                //
                // Default recovery level is "low" (10% parity)
                // when --password is set WITHOUT --recovery —
                // matches the design-doc decision that recovery
                // is on-by-default (the user has to opt OUT, not
                // opt IN).
                if let Some(pwd) = password.as_deref() {
                    let recovery_level = match recovery.as_deref() {
                        Some(s) => RecoveryLevel::from_str(s).unwrap_or_else(|e| {
                            eprintln!("{}", e);
                            std::process::exit(2);
                        }),
                        None => RecoveryLevel::Low,
                    };
                    let opts = EncryptOptions {
                        password: pwd.as_bytes(),
                        recovery: recovery_level,
                        preset: KdfPreset::Interactive,
                    };
                    let out = compress_encrypted(&bytes, &opts, |_ev| {}).expect("compress encrypted");
                    write_output_maybe_split(output, &out, split_mb);
                    let ratio = bytes.len() as f64 / out.len().max(1) as f64;
                    let label = match recovery_level {
                        RecoveryLevel::Off => "NXE",
                        RecoveryLevel::Low => "NXR/low",
                        RecoveryLevel::High => "NXR/high",
                    };
                    eprintln!(
                        "{} -> {} ({:.2}x, encrypted+{})",
                        positional[1], output, ratio, label,
                    );
                } else {
                    let out = if matches!(backend_name, "v6" | "v6-extreme") {
                        // v6 needs the file extension to pick the right
                        // preprocessor. engine::compress_with only does
                        // conservative minify unconditionally, so we
                        // call the v6 entry point directly.
                        let ext = input.extension().and_then(|e| e.to_str());
                        let level = if backend_name == "v6-extreme" { 9 } else { 6 };
                        engine::compress_v6(&bytes, ext, level)
                    } else {
                        engine::compress_with(backend_name, &bytes, minify).expect("compress")
                    };
                    write_output_maybe_split(output, &out, split_mb);
                    let ratio = bytes.len() as f64 / out.len().max(1) as f64;
                    eprintln!(
                        "{} -> {} ({:.2}x, {})",
                        positional[1], output, ratio, backend_name,
                    );
                }
            }
        }
        "d" | "decompress" => {
            if positional.len() < 3 {
                eprintln!("usage: nexus d [OPTIONS] <input> <output>");
                std::process::exit(2);
            }
            // Fast streaming path for NXAR (single or .001 split) so multi-GB
            // archives never load into memory.
            {
                use std::io::Read;
                let in_path = Path::new(&positional[1]);
                let probe_path = if in_path.exists() {
                    in_path.to_path_buf()
                } else {
                    Path::new(&format!("{}.001", positional[1])).to_path_buf()
                };
                if let Ok(mut f) = fs::File::open(&probe_path) {
                    let mut magic = [0u8; 4];
                    if f.read_exact(&mut magic).is_ok() && &magic == b"NXAR" {
                        let out_path = Path::new(&positional[2]);
                        std::fs::create_dir_all(out_path).expect("create output dir");
                        let result = nexus_compress::nxar::decompress_directory_from_path(
                            in_path,
                            out_path,
                        )
                        .expect("decompress directory");
                        eprintln!(
                            "{} -> {} ({} files, {:.2}x)",
                            positional[1], positional[2], result.n_files, result.aggregate_ratio
                        );
                        return;
                    }
                }
            }
            let input = read_input_maybe_multipart(&positional[1]);
            // Auto-detect by magic.
            //
            // Order matters: check the encrypted magics FIRST
            // because both NXE\0 and NXR\0 start with 'N' and
            // would not collide with the others (NXS\0, NXS6,
            // NXAR), but we want to fail fast on the encrypted
            // path with a "password required" message before
            // trying the wrong decoder.
            if input.len() >= 4
                && (&input[0..4] == b"NXE\0" || &input[0..4] == b"NXR\0")
            {
                // Encrypted archive (Sprint 5.7.2). Requires
                // `--password` to decrypt.
                let Some(pwd) = password.as_deref() else {
                    eprintln!(
                        "error: {} is an encrypted archive (NXE/NXR magic); \
                         pass --password to decrypt",
                        positional[1]
                    );
                    std::process::exit(2);
                };
                let out = decompress_encrypted(&input, pwd.as_bytes(), |_ev| {})
                    .expect("decompress encrypted");
                fs::write(&positional[2], &out).expect("write output");
                eprintln!(
                    "{} -> {} ({} bytes, decrypted)",
                    positional[1],
                    positional[2],
                    out.len()
                );
            } else if (input.len() >= 5 && &input[0..5] == nexus_compress::solid_archive::MAGIC)
                || (input.len() >= 5 && &input[0..4] == b"NXS\0" && input[4] == 1)
            {
                // NXS6 solid archive. Output is a directory; we
                // write the preprocessed bytes of each file. LOSSY.
                let out_path = Path::new(&positional[2]);
                std::fs::create_dir_all(out_path).expect("create output dir");
                let (entries, solid) =
                    nexus_compress::solid_archive::decompress(&input).expect("solid decompress");
                let mut n = 0;
                for e in &entries {
                    let start = e.solid_offset as usize;
                    let end = start + e.pre_size as usize;
                    let bytes = &solid[start..end];
                    let target = out_path.join(&e.name);
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent).expect("create parent");
                    }
                    std::fs::write(&target, bytes).expect("write extracted file");
                    n += 1;
                }
                eprintln!(
                    "{} -> {} (SOLID v6, {} files, lossy)",
                    positional[1], positional[2], n
                );
            } else if input.len() >= 4 && &input[0..4] == b"NXAR" {
                let out_path = Path::new(&positional[2]);
                std::fs::create_dir_all(out_path).expect("create output dir");
                let result = nexus_compress::api::decompress_directory(&input, out_path)
                    .expect("decompress directory");
                eprintln!(
                    "{} -> {} ({} files, {:.2}x)",
                    positional[1], positional[2], result.n_files, result.aggregate_ratio
                );
            } else {
                let out = engine::decompress_any(&input).expect("decompress");
                fs::write(&positional[2], &out).expect("write output");
                eprintln!(
                    "{} -> {} ({} bytes)",
                    positional[1],
                    positional[2],
                    out.len()
                );
            }
        }
        "bench" => {
            // Delegate to the bin/bench_suite binary — but if we're
            // invoked as `nexus bench` from the lib, we just print
            // a hint.
            eprintln!("`nexus bench` is moved to the bench_suite binary. Run:");
            eprintln!("    cargo run --release --bin bench_suite");
        }
        "profile" => {
            // Sprint 5.7.31 — compress a file and print the engine
            // profile counters on exit. Useful for figuring out
            // WHERE the encoder spends time before deciding on
            // optimisations.
            if positional.len() < 2 {
                eprintln!("usage: nexus profile <input> [output]");
                std::process::exit(2);
            }
            let input = fs::read(&positional[1]).expect("read input");
            // The ProfileGuard resets the counters on construction
            // and prints the report on drop. The Drop also fires
            // on early exit (panic), which is exactly what we want.
            let _guard = nexus_compress::profile::ProfileGuard::new();
            let result = nexus_compress::api::compress_bytes(&input);
            // Write the output file if asked, otherwise drop it.
            if let Some(out_path) = positional.get(2) {
                fs::write(out_path, &result.compressed).expect("write output");
            }
            eprintln!(
                "{} -> {} bytes (ratio {:.3})",
                positional[1],
                result.compressed.len(),
                input.len() as f64 / result.compressed.len().max(1) as f64
            );
        }
        _ => {
            eprintln!("unknown subcommand: {}", sub);
            print_help();
            std::process::exit(2);
        }
    }
}

/// Walk a directory recursively and return `(relative_path, bytes)`
/// for every regular file, sorted by relative path for determinism.
fn walk_dir(root: &Path) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                walk(root, &path, out)?;
            } else if file_type.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(&path)?;
                out.push((rel, bytes));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn write_output_maybe_split(output: &str, data: &[u8], split_mb: Option<usize>) {
    let chunk_bytes = split_mb
        .filter(|&mb| mb > 0)
        .map(|mb| mb.saturating_mul(1024 * 1024));
    if let Some(limit) = chunk_bytes {
        if data.len() > limit {
            let _ = fs::remove_file(output);
            let mut idx = 1usize;
            for chunk in data.chunks(limit) {
                let part_path = format!("{}.{:03}", output, idx);
                fs::write(&part_path, chunk).expect("write split volume");
                idx += 1;
            }
            eprintln!("split into {} volume(s) ({} MB each max)", idx - 1, split_mb.unwrap());
            return;
        }
    }
    fs::write(output, data).expect("write output");
}

fn read_input_maybe_multipart(path: &str) -> Vec<u8> {
    let p = Path::new(path);
    let base = if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        if ext.len() == 3 && ext.chars().all(|c| c.is_ascii_digit()) {
            let stem = path.strip_suffix(&format!(".{}", ext)).unwrap_or(path);
            Some(stem.to_string())
        } else {
            None
        }
    } else {
        None
    };

    if let Some(prefix) = base {
        let mut combined = Vec::new();
        let mut idx = 1usize;
        loop {
            let part = format!("{}.{:03}", prefix, idx);
            if !Path::new(&part).exists() {
                break;
            }
            combined.extend_from_slice(&fs::read(&part).expect("read split volume"));
            idx += 1;
        }
        if !combined.is_empty() {
            return combined;
        }
    }

    if !p.exists() && Path::new(&format!("{}.001", path)).exists() {
        let mut combined = Vec::new();
        let mut idx = 1usize;
        loop {
            let part = format!("{}.{:03}", path, idx);
            if !Path::new(&part).exists() {
                break;
            }
            combined.extend_from_slice(&fs::read(&part).expect("read split volume"));
            idx += 1;
        }
        return combined;
    }

    fs::read(path).expect("read input")
}
