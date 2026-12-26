#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Bound the global rayon pool BEFORE the app boots: BM25 corpus builds, doc
    // parsing and vector dot-product scans need only a few workers, and idle
    // rayon threads each pin ~1-2 MB of stack (plus arena slack) for the whole
    // process lifetime. Capping at 4 (min 2, max 4) also avoids oversubscribing
    // cores that tokio + ONNX Runtime threads are already using.
    let rayon_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 4);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(rayon_threads)
        .build_global();
    interview_assistant_rust_lib::run();
}
