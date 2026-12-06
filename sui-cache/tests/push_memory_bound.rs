//! The measured gate on `push_path` peak memory: a 256 MiB store path is
//! pushed into a `LocalStorage` and the heap growth while doing it must stay
//! far below the NAR's size. The positive control dumps the same path into one
//! buffer and must exceed the budget, so the meter can see the failure.

mod meter;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use sui_cache::push::{NarCodec, push_path};
use sui_cache::signing::CacheSigner;
use sui_cache::{LocalStorage, StorageBackend};
use sui_compat::nar::NarWriter;
use sui_compat::narinfo::NarInfo;
use sui_compat::store_path_scan::NarDigester;

const NAR_BYTES: usize = 256 * 1024 * 1024;
const FILES: usize = 4;
const WRITE_BYTES: usize = 1024 * 1024;
const PEAK_BUDGET: usize = 64 * 1024 * 1024;
const KEY: &str = "0123456789abcdfghijklmnpqrsvwxyz";

fn store_path(root: &Path) -> std::path::PathBuf {
    let path = root.join(format!("nix/store/{KEY}-big-target"));
    std::fs::create_dir_all(path.join("deps")).unwrap();
    let mut chunk = vec![0u8; WRITE_BYTES];
    for f in 0..FILES {
        let mut out = std::fs::File::create(path.join("deps").join(format!("lib{f}.rlib"))).unwrap();
        for step in 0..NAR_BYTES / FILES / WRITE_BYTES {
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = ((i / 4096 + step + f) % 31) as u8;
            }
            out.write_all(&chunk).unwrap();
        }
    }
    path
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_store_path_is_pushed_without_becoming_resident() {
    let root = tempfile::tempdir().unwrap();
    let path = store_path(root.path());

    let (control, dumped) = meter::peak_growth(|| async {
        let mut buf = Vec::new();
        NarWriter::write_path(&mut buf, &path).unwrap();
        buf.len()
    })
    .await;
    assert!(dumped >= NAR_BYTES);
    assert!(
        control > PEAK_BUDGET,
        "positive control: dumping the {NAR_BYTES}-byte path into one buffer peaked at {control} bytes, \
         under the {PEAK_BUDGET}-byte budget, so the meter cannot see the failure it gates"
    );

    let cache = tempfile::tempdir().unwrap();
    let storage = LocalStorage::new(cache.path());
    let signer = CacheSigner::generate("push-memory-bound".to_string());
    let store_path = path.to_str().unwrap().to_string();
    let universe = BTreeSet::<String>::new();
    let (peak, pushed) = meter::peak_growth(|| {
        push_path(
            &storage,
            &signer,
            &store_path,
            KEY,
            &[],
            None,
            NarCodec::default(),
            &universe,
            None,
        )
    })
    .await;
    let pushed = pushed.unwrap();
    eprintln!("nar={dumped} budget={PEAK_BUDGET} control_peak={control} push_peak={peak}");
    assert!(
        peak <= PEAK_BUDGET,
        "push_path peaked at {peak} bytes of heap growth for a {dumped}-byte NAR, over the \
         {PEAK_BUDGET}-byte budget: the NAR is resident, not streamed"
    );

    let digest = NarDigester::of_path(&path).unwrap();
    assert_eq!(pushed.nar_size, digest.size);
    let text = storage.get_narinfo(KEY).await.unwrap().unwrap();
    let info = NarInfo::parse(&text).unwrap();
    assert_eq!(info.nar_size, digest.size);
    assert_eq!(info.file_size, pushed.compressed_size);
    assert_eq!(info.nar_hash, format!("sha256:{}", hex(&digest.sha256)));
    sui_cache::admit_stored(&storage, KEY, &text, &BTreeSet::<String>::new()).await.unwrap();
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
