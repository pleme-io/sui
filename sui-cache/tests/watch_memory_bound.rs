mod meter;

use sui_cache::LocalStorage;
use sui_cache::config::WatchConfig;
use sui_cache::watch::fixture::{MemPaths, NAR};
use sui_cache::watch::{LocalPaths, PathDigest, Watcher};

const SMALL: usize = 20_000;
const LARGE: usize = 200_000;
const PASSES: usize = 8;
const GROWTH: usize = 300;
const MAX_HELD: usize = 1_000;
const PEAK_BUDGET: usize = 8 * 1024 * 1024;
const RETAINED_BUDGET: usize = 1024 * 1024;
const SIZE_SLACK: usize = 64 * 1024;

struct Run {
    peak: usize,
    retained: Vec<usize>,
    held: usize,
}

async fn run(store: usize, initial_reconcile: bool) -> Run {
    let local = MemPaths::sized(store + PASSES * GROWTH);
    local.show(0, store);
    let dir = tempfile::tempdir().unwrap();
    let storage = LocalStorage::new(dir.path());
    let config = WatchConfig { max_held: MAX_HELD, ..WatchConfig::default() };
    let base = meter::live();
    let mut watcher = Watcher::start(&local, initial_reconcile, 200, &config).await.unwrap();
    let mut peak = 0;
    let mut retained = Vec::new();
    for pass in 1..=PASSES {
        local.show(pass * GROWTH, store + pass * GROWTH);
        let (grew, plan) = meter::peak_growth(|| watcher.plan(&local, &storage)).await;
        let plan = plan.unwrap();
        peak = peak.max(grew);
        for (h, _) in &plan.to_capture {
            watcher.refused(h, PathDigest::new(NAR, []));
        }
        drop(plan);
        retained.push(meter::live().saturating_sub(base));
    }
    let held = watcher.retained().held;
    drop(watcher);
    Run { peak, retained, held }
}

#[tokio::test]
async fn the_watch_working_set_does_not_grow_with_the_store() {
    let control = MemPaths::sized(LARGE);
    let (whole, rows) = meter::peak_growth(|| control.page_after(0, u64::MAX)).await;
    let rows = rows.unwrap();
    assert_eq!(rows.len(), LARGE);
    drop(rows);
    assert!(
        whole > PEAK_BUDGET,
        "positive control: reading the whole {LARGE}-path store at once peaked at {whole} bytes, under the \
         {PEAK_BUDGET}-byte budget, so the meter cannot see the failure it gates"
    );
    drop(control);

    for initial_reconcile in [false, true] {
        let small = run(SMALL, initial_reconcile).await;
        let large = run(LARGE, initial_reconcile).await;
        eprintln!(
            "initial_reconcile={initial_reconcile} small: peak={} retained={:?} held={} | large: peak={} retained={:?} held={}",
            small.peak, small.retained, small.held, large.peak, large.retained, large.held
        );
        assert!(
            large.peak <= PEAK_BUDGET,
            "a pass over {LARGE} paths peaked at {} bytes, over {PEAK_BUDGET}: the scan is materialized, not paged",
            large.peak
        );
        assert!(large.held <= MAX_HELD, "{} refusals held, cap {MAX_HELD}", large.held);
        let last = *large.retained.last().unwrap();
        assert!(last <= RETAINED_BUDGET, "{last} bytes retained across passes, over {RETAINED_BUDGET}");
        let small_last = *small.retained.last().unwrap();
        assert!(
            last.abs_diff(small_last) <= SIZE_SLACK,
            "retained state follows store size: {small_last} bytes at {SMALL} paths, {last} at {LARGE}"
        );
        let settled = large.retained[PASSES - 3];
        assert!(
            last.abs_diff(settled) <= SIZE_SLACK,
            "retained state keeps growing pass over pass: {:?}",
            large.retained
        );
    }
}
