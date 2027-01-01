use ring::signature::{UnparsedPublicKey, ED25519};

pub const KEYS: [[u8; 32]; 2] = [
    hex(b"0b52dea5e2f09b3904660ba548b7b2404009267c2d6b77b071ed9a079b502584"),
    hex(b"443b627faeee6a8c013a53c3ff71c2e39009039b6b8317d572dbad289ec5742c"),
];

const PURPOSE: &[u8] = b"framecorder release v1\n";

const fn hex(text: &[u8; 64]) -> [u8; 32] {
    const fn digit(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("a key is lowercase hex"),
        }
    }
    let mut out = [0; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = digit(text[2 * i]) << 4 | digit(text[2 * i + 1]);
        i += 1;
    }
    out
}

#[derive(Debug, PartialEq)]
pub struct Listing {
    pub sum: String,
    pub name: String,
    pub version: String,
}

pub fn verify(listing: &str, signature: &str, keys: &[[u8; 32]]) -> Option<Listing> {
    let signature = signature.trim();
    if signature.len() != 128 || !signature.is_ascii() {
        return None;
    }
    let signature: Vec<u8> = (0..64).map(|i| u8::from_str_radix(&signature[2 * i..2 * i + 2], 16)).collect::<Result<_, _>>().ok()?;
    let message = [PURPOSE, listing.as_bytes()].concat();
    if !keys.iter().any(|key| UnparsedPublicKey::new(&ED25519, key).verify(&message, &signature).is_ok()) {
        return None;
    }
    let mut lines = listing.lines();
    let (sum, name) = lines.next()?.split_once("  ")?;
    let version = lines.find_map(|l| l.strip_prefix("version "))?.trim();
    let hex = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (hex && !name.is_empty() && !version.is_empty()).then(|| Listing { sum: sum.into(), name: name.into(), version: version.into() })
}

pub fn nightly_id() -> Option<&'static str> {
    option_env!("FRAMECORDER_NIGHTLY").filter(|id| !id.is_empty())
}

pub fn current_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match nightly_id() {
        Some(id) => format!("{version}-nightly.{id}"),
        None => version.to_string(),
    }
}

fn parts(v: &str) -> Vec<u64> {
    v.trim_start_matches('v').split(['.', '-']).map_while(|p| p.parse().ok()).collect()
}

pub fn nightly_date(version: &str) -> Option<u32> {
    let (_, id) = version.split_once("-nightly.")?;
    let (date, sha) = id.split_once('.')?;
    if date.len() != 8 || sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    date.parse().ok()
}

pub fn at_least(version: &str, current: &str) -> bool {
    if parts(version) < parts(current) {
        return false;
    }
    match (nightly_date(version), nightly_date(current)) {
        (Some(new), Some(old)) => new >= old,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn a_release_counts_only_as_it_was_signed() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let ours = [pair.public_key().as_ref().try_into().unwrap()];
        let sum = "ab".repeat(32);
        let listing = format!("{sum}  framecorder-arm64.tar.gz\nversion 0.2.1\n");
        let sign = |text: &str| pair.sign(&[PURPOSE, text.as_bytes()].concat()).as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>();
        let signature = sign(&listing);

        let read = verify(&listing, &format!("{signature}\n"), &ours).unwrap();
        assert_eq!(read, Listing { sum: sum.clone(), name: "framecorder-arm64.tar.gz".into(), version: "0.2.1".into() });
        for changed in [listing.replace("ab", "cd"), listing.replace("arm64", "evil"), listing.replace("0.2.1", "9.9.9")] {
            assert_eq!(verify(&changed, &signature, &ours), None, "{changed}");
        }
        assert_eq!(verify(&listing, &signature, &KEYS), None);
        assert_eq!(verify("hello\n", &sign("hello\n"), &ours), None);
        for junk in ["", "zz", &signature[2..], &format!("{}é", &signature[..126])] {
            assert_eq!(verify(&listing, junk, &ours), None, "{junk}");
        }
    }

    #[test]
    fn what_sign_sh_signs_is_what_installs_accept() {
        let listing = "e1b4ae11edeff39246d89d887c09d87b72980afb4f01302a14fb7ed24fcf4f6b  interop-test\nversion 0.0.0\n";
        let signature = "2f6e956640fce2668bf2154dda794587954cc89afb0b0d9aeb76d480760e65bec6c167bf35b122b577fd875d28df516b5e9c48119d16a338cdc9586a5538e90a\n";
        assert_eq!(verify(listing, signature, &KEYS).map(|l| l.name), Some("interop-test".into()));
    }

    #[test]
    fn nightly_dates_order_builds_without_ordering_commit_hashes() {
        let current = "0.2.1-nightly.20261218.ba6d571";
        assert!(at_least(current, current));
        assert!(at_least(current, "0.2.1"));
        assert!(at_least("0.2.1", current));
        assert!(at_least("0.2.1-nightly.20261218.0123456", current));
        assert!(at_least("0.2.1-nightly.20270101.1234567", current));
        assert!(!at_least("0.2.1-nightly.20261217.fffffff", current));
        assert!(!at_least("0.2.0-nightly.20261219.1234567", current));
    }

    #[test]
    fn a_release_cant_take_an_install_backwards() {
        assert!(at_least("0.2.1", "0.2.0") && at_least("0.2.0", "0.2.0") && at_least("v0.10.0", "0.9.9") && at_least("1.0.0", "0.99.99"));
        assert!(!at_least("0.1.4", "0.2.0") && !at_least("0.2", "0.2.0") && !at_least("", "0.2.0"));
    }
}
