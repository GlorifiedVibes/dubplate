//! Converts saved stems to the 16-bit layout and says how far each moved from the f32 original.
//!
//! `cargo run --release -p dubplate-engine --example stemspack [--write] [folder]`: the folder defaults to the stems
//! folder in use. Without `--write` it only measures (nothing is changed). Dubplate converts a file itself when it
//! next loads it; this does the lot at once.

use dubplate_engine::stems::{read_stems_file, write_stems_file};

fn db(signal: f64, noise: f64) -> f64 {
    10.0 * (signal / noise.max(1e-30)).log10()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let write = args.iter().any(|a| a == "--write");
    let dir = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(dubplate_engine::storage::stems_dir);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("stems folder")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "stems"))
        .collect();
    files.sort();
    let tmp = std::env::temp_dir().join(format!("stemspack-{}.stems", std::process::id()));
    let (mut before, mut after, mut worst_mix) = (0u64, 0u64, f64::INFINITY);
    println!("file\tmix_snr_db\tworst_stem_snr_db\tmb_before\tmb_after");
    for f in files {
        let size = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
        let Some((stems, old)) = read_stems_file(&f) else {
            println!("{}\tunreadable or another version: left alone", f.display());
            continue;
        };
        if !old {
            before += size;
            after += size;
            continue;
        }
        write_stems_file(&tmp, &stems).expect("write");
        let (back, _) = read_stems_file(&tmp).expect("read back");
        let new_size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        let a = [&stems.drums, &stems.bass, &stems.other, &stems.vocals];
        let b = [&back.drums, &back.bass, &back.other, &back.vocals];
        let mut worst_stem = f64::INFINITY;
        for (x, y) in a.iter().zip(b.iter()) {
            let (s, n) = x
                .iter()
                .zip(y.iter())
                .fold((0.0f64, 0.0f64), |(s, n), (p, q)| (s + (*p as f64).powi(2), n + ((p - q) as f64).powi(2)));
            if s > 0.0 {
                worst_stem = worst_stem.min(db(s, n));
            }
        }
        let (mut s, mut n) = (0.0f64, 0.0f64);
        for i in 0..stems.drums.len() {
            let mix: f64 = a.iter().map(|x| x[i] as f64).sum();
            let err: f64 = a.iter().zip(b.iter()).map(|(x, y)| (x[i] - y[i]) as f64).sum();
            s += mix * mix;
            n += err * err;
        }
        worst_mix = worst_mix.min(db(s, n));
        println!(
            "{}\t{:.1}\t{:.1}\t{:.0}\t{:.0}",
            f.file_name().unwrap().to_string_lossy(),
            db(s, n),
            worst_stem,
            size as f64 / 1e6,
            new_size as f64 / 1e6
        );
        before += size;
        after += new_size;
        if write {
            write_stems_file(&f, &stems).expect("convert");
        }
    }
    let _ = std::fs::remove_file(&tmp);
    println!(
        "total {:.1} GB -> {:.1} GB; worst mix signal-to-error {:.1} dB{}",
        before as f64 / 1e9,
        after as f64 / 1e9,
        worst_mix,
        if write { "" } else { " (measured only; --write converts)" }
    );
}
