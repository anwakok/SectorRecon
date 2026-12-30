use std::sync::Barrier;

use sector_recon_lib::features::icons::icon_rgba;

/// The grid asks for every visible extension at once, before the shell has loaded its icon cache.
/// Kept in its own file so that these are the first shell calls of the process.
#[test]
fn icons_requested_at_the_same_time_all_arrive() {
    const EXTENSIONS: [&str; 16] = [
        "sys", "dll", "exe", "txt", "log", "png", "mp4", "zip", "json", "bin", "vhdx", "ini", "html",
        "pdf", "bat", "xml",
    ];
    let start = Barrier::new(EXTENSIONS.len());
    let missing: Vec<&str> = std::thread::scope(|scope| {
        let workers: Vec<_> = EXTENSIONS
            .iter()
            .map(|&ext| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let ok = (0..5).all(|_| icon_rgba(ext, false).is_some());
                    (!ok).then_some(ext)
                })
            })
            .collect();
        workers.into_iter().filter_map(|w| w.join().unwrap()).collect()
    });
    assert!(missing.is_empty(), "no icon for {missing:?}");
}
