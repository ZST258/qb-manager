use std::hint::black_box;
use std::time::Instant;

use qb_manager::dup::build_qb_index;
use qb_manager::qb::Torrent;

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
    let torrents: Vec<_> = (0..1_000).map(torrent).collect();
    let start = Instant::now();
    for _ in 0..100 {
        let index = build_qb_index(black_box(&torrents), "", &[]);
        assert_eq!(index.len(), 1_000);
        black_box(index);
    }
    println!("1000-torrent index: {:?} per build", start.elapsed() / 100);
}
