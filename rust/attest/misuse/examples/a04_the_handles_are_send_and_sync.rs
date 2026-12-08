// EXPECT: RUNTIME
// MISUSE: an attestor, a reader, an attestation and a stored row cross threads (the organs run on a multi-threaded runtime).
use misuse::*;
fn assert_send_sync<T: Send + Sync>() {}
fn main() {
    assert_send_sync::<Function<Word, u64>>();
    assert_send_sync::<Attestor<Word, u64>>();
    assert_send_sync::<Reader<Word, u64>>();
    assert_send_sync::<Attestation<Word, u64>>();
    assert_send_sync::<Stored<u64>>();
    runtime("all Send + Sync");
}
