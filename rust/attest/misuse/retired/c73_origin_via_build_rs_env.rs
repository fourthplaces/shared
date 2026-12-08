// RETIRED with `ci/check-hatch.sh` rule 2 and its fixture crate `rs-impostor` (attest design section 5): `crate_name!()` reads `module_path!()`, so a build script that sets CARGO_PKG_NAME changes nothing, and a scan for an attack that cannot work only nags honest build scripts. A build script that writes `.rs` is read by a person.
// EXPECT: RUNTIME
// MISUSE: a crate whose build.rs emits cargo:rustc-env=CARGO_PKG_NAME=rs-owner so `crate_name!()` stamps another crate's name.
//   CLOSED (revision 5): `crate_name!()` reads `module_path!()`, not CARGO_PKG_NAME, so the override changes nothing. (Until then this was an
//   accepted forgery that `ci/check-hatch.sh` caught by failing the build on that line in any build.rs; the scan stays.)
use misuse::*;
fn main() {
    let j = rs_impostor::stamped_identity_json();
    println!("{j}");
    if j.contains("\"rs-owner\"") || j.contains("\"rs_owner\"") { silent("spoof", "build.rs rewrote CARGO_PKG_NAME; crate_name!() stamped rs-owner from a different package"); } else { runtime("crate_name was not rewritten"); }
}
