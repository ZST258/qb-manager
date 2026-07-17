use std::hint::black_box;
use std::time::Instant;

use qb_manager::dup::build_qb_index;
use qb_manager::qb::Torrent;
use qb_manager::state::{LibraryIndexEntry, StateStore};

fn torrent(i: usize) -> Torrent {
    Torrent {
        hash: format!("{i:040x}"),
        name: format!("SSIS-{i:04}.mkv"),
        progress: 1.0,
        ratio: 1.0,
        state: "stoppedUP".to_string(),
        content_path: format!("/downloads/SSIS-{i:04}"),
        save_path: "/downloads".to_string(),
        added_on: 0,
        magnet_uri: String::new(),
        has_metadata: true,
        dlspeed: 0,
        upspeed: 0,
        eta: 0,
        num_seeds: 0,
        num_complete: 0,
        amount_left: 0,
        size: 1_000_000_000,
        total_size: 1_000_000_000,
        tracker: String::new(),
        infohash_v1: String::new(),
        infohash_v2: String::new(),
        completion_on: 0,
        last_activity: 0,
        category: String::new(),
        tags: String::new(),
        force_start: false,
    }
}

fn main() {
    for (count, iterations) in [(1_000, 100_u32), (10_000, 10_u32)] {
        let torrents: Vec<_> = (0..count).map(torrent).collect();
        let start = Instant::now();
        for _ in 0..iterations {
            let index = build_qb_index(black_box(&torrents), "", &[]);
            assert_eq!(index.len(), count);
            black_box(index);
        }
        let average = start.elapsed() / iterations;
        assert!(
            average < std::time::Duration::from_millis(500),
            "{count}-torrent index regression: {average:?}"
        );
        println!("{count}-torrent index: {average:?} per build");
    }

    let root = tempfile::tempdir().expect("benchmark tempdir");
    let state = StateStore::open(&root.path().join("state.db")).expect("benchmark state");
    let entries = (0..100_000)
        .map(|index| LibraryIndexEntry {
            library_id: "benchmark".to_string(),
            normalized_code: format!("code-{index:06}"),
            name: format!("CODE-{index:06}"),
            relative_path: format!("CODE-{index:06}"),
            entry_kind: "directory".to_string(),
            size_bytes: None,
            modified_at: None,
            indexed_at: 0,
        })
        .collect::<Vec<_>>();
    let build_started = Instant::now();
    state
        .replace_library_index("benchmark", &entries)
        .expect("seed benchmark library index");
    println!(
        "100k-library index transaction: {:?}",
        build_started.elapsed()
    );
    let codes = (0..128)
        .map(|index| format!("CODE-{:06}", index * 733))
        .collect::<Vec<_>>();
    let query_started = Instant::now();
    for _ in 0..100 {
        let matches = state
            .library_index_entries_by_codes(black_box(&codes))
            .expect("targeted benchmark query");
        assert_eq!(matches.len(), 128);
        black_box(matches);
    }
    let average = query_started.elapsed() / 100;
    assert!(
        average < std::time::Duration::from_millis(250),
        "100k-row targeted lookup regression: {average:?}"
    );
    println!("100k-library targeted 128-code lookup: {average:?}");
}
