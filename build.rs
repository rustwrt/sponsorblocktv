// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    const KEYS: [&str; 3] = ["SBTV_BUILD_SOURCE_SHA", "SBTV_BUILD_ID", "SBTV_BUILD_REVISION"];
    for key in KEYS { println!("cargo:rerun-if-env-changed={key}"); }
    let source = std::env::var(KEYS[0]).ok();
    let pair = std::env::var(KEYS[1]).ok();
    let revision = std::env::var(KEYS[2]).ok();
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    match (&source, &pair, &revision) {
        (None, None, None) => {} // development build: deliberately no asserted identity
        (Some(s), Some(p), Some(r)) if hex(s,40) && hex(p,64)
            && r.parse::<u32>().is_ok_and(|v| v.to_string() == *r) =>
        {
            for (key,value) in KEYS.into_iter().zip([s,p,r]) {
                println!("cargo:rustc-env={key}={value}");
            }
        }
        _ => panic!("source SHA, pair build ID and revision must be supplied together and valid"),
    }
}
