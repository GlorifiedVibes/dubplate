//! Compares Dubplate's analysis with rekordbox's on a USB stick that rekordbox exported, track by track, using the
//! exact audio files rekordbox analysed: `rbcompare USB_ROOT [OUT.tsv] [-j N] [--limit N]`.
//!
//! For every `PIONEER/USBANLZ/**/ANLZ0000.DAT` it reads rekordbox's grid (and phrases from the `.EXT` beside it),
//! finds the audio by the path in the file, runs Dubplate's analysis as a track load does (genre hint, tempo, bar 1,
//! sections; nothing read from or written to the cache), and measures:
//! - tempo: the same, half or double (or another simple ratio), or different;
//! - where the kicks are relative to each grid (the same measure for both, so they compare), and how far apart the
//!   two grids' beats are: MP3s against the WAVs show whether a difference is the MP3 start offset;
//! - bar 1: whether the two agree, and if not by how many beats (rekordbox's bar 1 is not the truth either);
//! - phrases: how many of Dubplate's section starts land within a beat of a rekordbox phrase start, against chance.
//!
//! One row per track goes to OUT.tsv (default `rbcompare.tsv`), and a summary and the tracks to check by ear to the
//! terminal. Read-only: the stick (or a mounted image of it) is never written.
use dubplate_engine::anlz_read::{read_dat, read_phrases, RekordboxGrid};
use dubplate_engine::deck::WAVEFORM_CHUNK_FRAMES;
use dubplate_engine::decode::decode_pcm;
use dubplate_engine::waveform_data::WaveSummary;
use dubplate_engine::{bpm, downbeat, meta, Structure};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// How a tempo relates to rekordbox's.
fn tempo_class(ours: f64, rb: f64) -> &'static str {
    let r = ours / rb;
    let near = |x: f64, tol: f64| (r / x - 1.0).abs() < tol;
    if near(1.0, 0.002) {
        "same"
    } else if near(1.0, 0.01) {
        "close"
    } else if near(2.0, 0.01) {
        "double"
    } else if near(0.5, 0.01) {
        "half"
    } else if near(1.5, 0.01) || near(2.0 / 3.0, 0.01) || near(0.75, 0.01) || near(4.0 / 3.0, 0.01) {
        "3:2-ish"
    } else {
        "other"
    }
}

#[derive(Default, Clone)]
struct Row {
    file: String,
    kind: String,
    rb_bpm: f64,
    rb_dynamic: bool,
    ours_bpm: f64,
    tempo: &'static str,
    /// Kicks against each grid, ms (positive: the music is later than the grid), with their scatter.
    kicks_rb: Option<(f64, f64)>,
    kicks_ours: Option<(f64, f64)>,
    /// rekordbox's beats minus Dubplate's, ms, within half a beat (only for the same tempo).
    phase_ms: Option<f64>,
    /// Beats from Dubplate's bar 1 to rekordbox's (0..3), when the beats line up.
    bar1: Option<i64>,
    bar1_confidence: f32,
    rb_phrases: usize,
    our_sections: usize,
    /// Of Dubplate's section starts (after the first), how many are within a beat of a rekordbox phrase start, and
    /// how many would be by chance.
    phrase_hits: usize,
    phrase_chance: f64,
    /// rekordbox's grid moved for the MP3 start offset by the importer, ms.
    import_shift_ms: Option<f64>,
    /// Sub-bass (under ~100 Hz) peak level at Dubplate's beats over that at rekordbox's: above 1, Dubplate's beats
    /// have more of the kick. Only worth reading when the grids are far apart.
    low_ours_over_rb: Option<f64>,
    /// Sub-bass on Dubplate's beats against half a beat later (rekordbox not needed): below ~1 the kicks are probably
    /// on the off-beat of Dubplate's grid.
    low_ours_over_half: Option<f64>,
    /// Attack (rise of the envelope) on Dubplate's beats over half a beat later, in three bands: below 120 Hz,
    /// 150 Hz to 1.5 kHz, above 2.5 kHz. A kick starts sharply in all of them; a rolling bass swells in the lowest.
    rise_ours_over_half: [Option<f64>; 3],
    /// Dubplate's half-beat check (kicks half a beat from the first grid against on it; above ~1.5 it moved the grid).
    half_beat_ratio: f32,
    note: String,
}

fn compare(root: &Path, dat: &Path) -> Row {
    let mut row = Row { file: dat.display().to_string(), tempo: "-", ..Default::default() };
    let Some(rb) = std::fs::read(dat).ok().and_then(|b| read_dat(&b)) else {
        row.note = "no grid in the analysis file".into();
        return row;
    };
    let audio = root.join(rb.path.trim_start_matches(['/', '\\']));
    row.file = rb.path.clone();
    row.kind = audio.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let Some(t) = rb.tempo() else {
        row.note = "rekordbox's grid has no tempo".into();
        return row;
    };
    row.rb_bpm = t.bpm;
    row.rb_dynamic = t.dynamic;
    let phrases = std::fs::read(dat.with_extension("EXT")).ok().and_then(|b| read_phrases(&b));

    let Ok(pcm) = decode_pcm(&audio) else {
        row.note = format!("cannot decode {}", audio.display());
        return row;
    };
    let (ch, sr) = (pcm.channels.max(1), pcm.sample_rate);
    let samples = &pcm.samples;
    let chunk = WAVEFORM_CHUNK_FRAMES as f64 / sr as f64;
    let wave = WaveSummary::build(samples, ch, sr);
    let hint = meta::read_tags(&audio).genre.as_deref().and_then(bpm::tempo_hint_for_genre);
    let a = bpm::analyze_beats_hinted(samples, ch, sr, hint);
    if a.bpm <= 0.0 {
        row.note = "Dubplate found no tempo".into();
        return row;
    }
    row.ours_bpm = a.bpm as f64;
    row.tempo = tempo_class(row.ours_bpm, t.bpm);
    let d = downbeat::choose(&wave, &a, sr);
    let our_down_chunks = d.as_ref().map_or(a.offset_chunks, |d| d.anchor_chunks);
    row.bar1_confidence = d.as_ref().map_or(0.0, |d| d.confidence);
    let residue = d.as_ref().map_or(0, |d| d.residue);

    // the kicks against each grid, by the same measure
    let (curve, frame) = bpm::onset_curve_full(samples, ch, sr);
    let rb_grid = rb.to_grid(0.0, sr).expect("tempo was found above");
    let m_rb = bpm::measure_import_offset(&curve, frame, rb_grid.bpm, rb_grid.offset);
    row.kicks_rb = m_rb.as_ref().map(|m| (m.median_ms, m.spread_ms));
    row.import_shift_ms = m_rb.as_ref().and_then(|m| bpm::mp3_offset_shift(m, sr)).map(|s| s * 1000.0);
    row.kicks_ours =
        bpm::measure_import_offset(&curve, frame, a.bpm, our_down_chunks).map(|m| (m.median_ms, m.spread_ms));

    let our_down = our_down_chunks * chunk;
    row.half_beat_ratio = a.half_beat_ratio;
    let low = sub_bass(samples, ch, sr);
    let p = 60.0 / t.bpm;
    let (on_ours, on_rb) = (level_at_beats(&low, sr, our_down, p), level_at_beats(&low, sr, t.downbeat_secs, p));
    if on_rb > 0.0 {
        row.low_ours_over_rb = Some(on_ours / on_rb);
    }
    let pq = 60.0 / a.bpm as f64;
    let (on_ours_q, on_half) =
        (level_at_beats(&low, sr, our_down, pq), level_at_beats(&low, sr, our_down + pq / 2.0, pq));
    if on_half > 0.0 {
        row.low_ours_over_half = Some(on_ours_q / on_half);
    }
    for (i, (lo, hi)) in
        [(None, Some(120.0)), (Some(150.0), Some(1500.0)), (Some(2500.0), None)].into_iter().enumerate()
    {
        let env = band_env_1k(samples, ch, sr, lo, hi);
        let (on, off) = (rise_at_beats(&env, our_down, pq), rise_at_beats(&env, our_down + pq / 2.0, pq));
        if off > 0.0 {
            row.rise_ours_over_half[i] = Some(on / off);
        }
    }
    if matches!(row.tempo, "same" | "close") {
        let p = 60.0 / t.bpm;
        let d = (t.downbeat_secs - our_down).rem_euclid(p);
        let d = if d > p / 2.0 { d - p } else { d };
        row.phase_ms = Some(d * 1000.0);
        // bar 1 only means something when the beats themselves line up (within a quarter of a beat)
        if d.abs() < p / 4.0 {
            row.bar1 = Some((((t.downbeat_secs - our_down) / p).round() as i64).rem_euclid(4));
        }
    }

    // sections against phrases
    let period = 60.0 / a.bpm as f64;
    let s = Structure::analyse(&wave, period, a.phase_chunks * chunk, residue);
    row.our_sections = s.sections.len();
    if let Some(ph) = phrases {
        let starts = phrase_secs(&rb, &ph.phrases.iter().map(|p| p.beat).collect::<Vec<_>>());
        row.rb_phrases = starts.len();
        let tol = 60.0 / t.bpm;
        let ours: Vec<f64> = s.sections.iter().skip(1).map(|x| x.start_secs).collect();
        let theirs: Vec<f64> = starts.iter().skip(1).copied().collect();
        row.phrase_hits = ours.iter().filter(|&&x| theirs.iter().any(|&y| (x - y).abs() <= tol)).count();
        let span = rb.last_secs().max(1.0);
        row.phrase_chance = ours.len() as f64 * (theirs.len() as f64 * 2.0 * tol / span).min(1.0);
    }
    row
}

/// Mono sub-bass envelope: two one-pole low-passes at 100 Hz, rectified.
fn sub_bass(samples: &[f32], ch: usize, sr: u32) -> Vec<f32> {
    let a = (-2.0 * std::f64::consts::PI * 100.0 / sr as f64).exp() as f32;
    let (mut y1, mut y2) = (0.0f32, 0.0f32);
    samples
        .chunks_exact(ch)
        .map(|f| {
            let m = f.iter().sum::<f32>() / ch as f32;
            y1 = a * y1 + (1.0 - a) * m;
            y2 = a * y2 + (1.0 - a) * y1;
            y2.abs()
        })
        .collect()
}

/// Mono envelope of one band (high-passed at `lo`, low-passed at `hi`, two poles each), smoothed over ~3 ms and
/// kept every millisecond.
fn band_env_1k(samples: &[f32], ch: usize, sr: u32, lo: Option<f64>, hi: Option<f64>) -> Vec<f32> {
    let coef = |f: f64| (-2.0 * std::f64::consts::PI * f / sr as f64).exp() as f32;
    let (ah, al, asm) = (hi.map(coef), lo.map(coef), coef(50.0));
    let (mut h1, mut h2, mut l1, mut l2, mut e) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let step = (sr / 1000).max(1) as usize;
    let mut out = Vec::with_capacity(samples.len() / ch / step + 1);
    for (n, f) in samples.chunks_exact(ch).enumerate() {
        let mut x = f.iter().sum::<f32>() / ch as f32;
        if let Some(a) = ah {
            h1 = a * h1 + (1.0 - a) * x;
            h2 = a * h2 + (1.0 - a) * h1;
            x = h2;
        }
        if let Some(a) = al {
            l1 = a * l1 + (1.0 - a) * x;
            l2 = a * l2 + (1.0 - a) * l1;
            x -= l2;
        }
        e = asm * e + (1.0 - asm) * x.abs();
        if n % step == 0 {
            out.push(e);
        }
    }
    out
}

/// Median over the beats of the steepest 8 ms rise of a 1 kHz envelope from 10 ms before each beat to 25 ms after.
fn rise_at_beats(env: &[f32], first: f64, period: f64) -> f64 {
    let mut v = Vec::new();
    let mut k = (-first / period).ceil() as i64;
    loop {
        let b = ((first + k as f64 * period) * 1000.0) as usize;
        k += 1;
        if b + 25 >= env.len() {
            break;
        }
        if b < 20 {
            continue;
        }
        let r = (b - 10..b + 25).map(|j| env[j] - env[j - 8]).fold(0.0f32, f32::max);
        v.push(r as f64);
    }
    median(v).unwrap_or(0.0)
}

/// Median over the beats of a grid (first beat `first` s, `period` s) of the envelope's peak within 15 ms after
/// each beat: a kick's low end peaks a few ms after its start.
fn level_at_beats(env: &[f32], sr: u32, first: f64, period: f64) -> f64 {
    let sr = sr as f64;
    let w = (0.015 * sr) as usize;
    let mut v = Vec::new();
    let mut k = (-first / period).ceil() as i64;
    loop {
        let i = ((first + k as f64 * period) * sr) as usize;
        k += 1;
        if i + w >= env.len() {
            break;
        }
        v.push(env[i..i + w].iter().cloned().fold(0.0f32, f32::max) as f64);
    }
    median(v).unwrap_or(0.0)
}

/// Times of rekordbox's phrase starts: phrase beats count the grid's beats from 1.
fn phrase_secs(rb: &RekordboxGrid, beats: &[u16]) -> Vec<f64> {
    beats.iter().filter_map(|&b| rb.beats.get((b as usize).checked_sub(1)?)).map(|b| b.ms as f64 / 1000.0).collect()
}

fn find_dats(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            find_dats(&p, out);
        } else if p.file_name().is_some_and(|n| n == "ANLZ0000.DAT") {
            out.push(p);
        }
    }
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(v[v.len() / 2])
}

fn fmt(x: Option<f64>) -> String {
    x.map_or("-".into(), |x| format!("{x:+.1}"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag =
        |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok());
    let jobs: usize = flag("-j").unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let limit: usize = flag("--limit").unwrap_or(usize::MAX);
    let mut plain = Vec::new();
    let mut skip = false;
    for a in &args {
        if skip {
            skip = false;
        } else if a == "-j" || a == "--limit" {
            skip = true;
        } else {
            plain.push(a.clone());
        }
    }
    let Some(root) = plain.first().map(PathBuf::from) else {
        eprintln!("usage: rbcompare USB_ROOT [OUT.tsv] [-j N] [--limit N]");
        std::process::exit(2);
    };
    let out = plain.get(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("rbcompare.tsv"));
    let mut dats = Vec::new();
    find_dats(&root.join("PIONEER/USBANLZ"), &mut dats);
    dats.sort();
    dats.truncate(limit);
    if dats.is_empty() {
        eprintln!("no PIONEER/USBANLZ/**/ANLZ0000.DAT under {}", root.display());
        std::process::exit(1);
    }
    eprintln!("{} tracks, {} at a time", dats.len(), jobs);

    let next = AtomicUsize::new(0);
    let rows: Mutex<Vec<(usize, Row)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(dat) = dats.get(i) else { break };
                let r = compare(&root, dat);
                let mut all = rows.lock().unwrap();
                all.push((i, r));
                if all.len().is_multiple_of(20) {
                    eprintln!("  {}/{}", all.len(), dats.len());
                }
            });
        }
    });
    let mut rows = rows.into_inner().unwrap();
    rows.sort_by_key(|r| r.0);
    let rows: Vec<Row> = rows.into_iter().map(|r| r.1).collect();

    let mut tsv = String::from(
        "file\tkind\trb_bpm\trb_dynamic\tours_bpm\ttempo\tkicks_vs_rb_ms\trb_spread\tkicks_vs_ours_ms\tours_spread\t\
         rb_minus_ours_ms\tbar1_shift\tbar1_confidence\trb_phrases\tour_sections\tphrase_hits\tphrase_chance\t\
         import_shift_ms\tlow_ours_over_rb\tlow_ours_over_half\trise_low\trise_mid\trise_high\thalf_beat_ratio\tnote\n",
    );
    for r in &rows {
        tsv += &format!(
            "{}\t{}\t{:.3}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.1}\t{}\t{}\t{}\t{:.1}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{}\n",
            r.file,
            r.kind,
            r.rb_bpm,
            r.rb_dynamic,
            r.ours_bpm,
            r.tempo,
            fmt(r.kicks_rb.map(|k| k.0)),
            fmt(r.kicks_rb.map(|k| k.1)),
            fmt(r.kicks_ours.map(|k| k.0)),
            fmt(r.kicks_ours.map(|k| k.1)),
            fmt(r.phase_ms),
            r.bar1.map_or("-".into(), |b| b.to_string()),
            r.bar1_confidence,
            r.rb_phrases,
            r.our_sections,
            r.phrase_hits,
            r.phrase_chance,
            fmt(r.import_shift_ms),
            r.low_ours_over_rb.map_or("-".into(), |x| format!("{x:.2}")),
            r.low_ours_over_half.map_or("-".into(), |x| format!("{x:.2}")),
            r.rise_ours_over_half[0].map_or("-".into(), |x| format!("{x:.2}")),
            r.rise_ours_over_half[1].map_or("-".into(), |x| format!("{x:.2}")),
            r.rise_ours_over_half[2].map_or("-".into(), |x| format!("{x:.2}")),
            r.half_beat_ratio,
            r.note
        );
    }
    std::fs::write(&out, tsv).expect("write the table");

    // ── summary ──
    let done: Vec<&Row> = rows.iter().filter(|r| r.note.is_empty()).collect();
    println!("\n{} tracks compared ({} skipped: see the note column)", done.len(), rows.len() - done.len());
    println!("\nTempo against rekordbox:");
    for c in ["same", "close", "double", "half", "3:2-ish", "other"] {
        let n = done.iter().filter(|r| r.tempo == c).count();
        println!("  {c:8} {n:4}  {:5.1}%", 100.0 * n as f64 / done.len().max(1) as f64);
    }
    let dynamic = done.iter().filter(|r| r.rb_dynamic).count();
    println!("  (rekordbox has a dynamic grid on {dynamic})");

    println!("\nWhere the kicks are, median ms (positive: the music is later than the grid), same tempo only:");
    println!("  {:6} {:>5} {:>14} {:>14} {:>16}", "kind", "n", "vs rekordbox", "vs Dubplate", "rekordbox-ours");
    let same: Vec<&&Row> = done.iter().filter(|r| r.tempo == "same").collect();
    let mut kinds: Vec<String> = same.iter().map(|r| r.kind.clone()).collect();
    kinds.sort();
    kinds.dedup();
    for k in &kinds {
        let of = |f: &dyn Fn(&Row) -> Option<f64>| {
            median(same.iter().filter(|r| &r.kind == k).filter_map(|r| f(r)).collect())
        };
        println!(
            "  {:6} {:>5} {:>14} {:>14} {:>16}",
            k,
            same.iter().filter(|r| &r.kind == k).count(),
            fmt(of(&|r| r.kicks_rb.map(|x| x.0))),
            fmt(of(&|r| r.kicks_ours.map(|x| x.0))),
            fmt(of(&|r| r.phase_ms))
        );
    }
    let off = |lim: f64| same.iter().filter(|r| r.phase_ms.is_some_and(|p| p.abs() > lim)).count();
    println!("  beats more than 10 ms apart: {}, more than 25 ms: {}", off(10.0), off(25.0));

    let b: Vec<i64> = done.iter().filter_map(|r| r.bar1).collect();
    println!("\nBar 1 (where the beats line up, {} tracks):", b.len());
    for k in 0..4 {
        let n = b.iter().filter(|&&x| x == k).count();
        let what =
            ["agree", "rekordbox 1 beat later", "2 beats apart (half a bar)", "rekordbox 1 beat earlier"][k as usize];
        println!("  {what:28} {n:4}  {:5.1}%", 100.0 * n as f64 / b.len().max(1) as f64);
    }

    let (hits, chance, starts): (usize, f64, usize) = done
        .iter()
        .filter(|r| r.rb_phrases > 1)
        .fold((0, 0.0, 0), |a, r| (a.0 + r.phrase_hits, a.1 + r.phrase_chance, a.2 + r.our_sections.saturating_sub(1)));
    println!(
        "\nSections: {hits} of {starts} section starts within a beat of a rekordbox phrase start ({:.0}%), chance {:.0}",
        100.0 * hits as f64 / starts.max(1) as f64,
        chance
    );

    println!("\nTo check by ear (tempo not the same, or bar 1 apart with a confident Dubplate answer):");
    for r in done.iter().filter(|r| !matches!(r.tempo, "same" | "close")) {
        println!("  tempo {:8} rekordbox {:7.2}  Dubplate {:7.2}  {}", r.tempo, r.rb_bpm, r.ours_bpm, r.file);
    }
    for r in done.iter().filter(|r| r.phase_ms.is_some_and(|p| p.abs() > 25.0)) {
        let p = r.phase_ms.unwrap();
        let half = p.abs() > 0.4 * 60_000.0 / r.rb_bpm;
        println!(
            "  beats {:+.0} ms apart{}  {}",
            p,
            if half { " (half a beat: one of them is on the off-beat)" } else { "" },
            r.file
        );
    }
    for r in done.iter().filter(|r| r.bar1.is_some_and(|b| b != 0) && r.bar1_confidence >= 1.0) {
        println!("  bar 1 +{} beat(s), confidence {:.1}  {}", r.bar1.unwrap(), r.bar1_confidence, r.file);
    }
    for r in rows.iter().filter(|r| !r.note.is_empty()) {
        println!("  skipped: {} ({})", r.file, r.note);
    }
    println!("\nTable: {}", out.display());
}
