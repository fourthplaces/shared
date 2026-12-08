// EXPECT: SILENT spoof
// MISUSE: an Attestation conjured with `unsafe` (transmuted from bytes). ACCEPTED: needs `unsafe` in the caller's crate; the library forbids it
//   for itself.
use misuse::*;
fn main() {
    // an Attestation conjured from nothing: the library forbids `unsafe` for itself, and cannot for the caller
    let bytes = [0u8; 4096];
    let forged: Attestation<Word, u64> = unsafe { std::mem::transmute_copy(&bytes) };
    std::mem::forget(forged);
    silent("spoof", "transmute compiled (needs `unsafe` in the caller's crate)");
}
