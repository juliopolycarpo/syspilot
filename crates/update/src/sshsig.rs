//! OpenSSH file signatures (`ssh-keygen -Y sign`), Ed25519 only.
//!
//! A release is signed with an SSH key the maintainer keeps outside the
//! build. The signature file is the armoured `SSHSIG` structure of
//! OpenSSH's `PROTOCOL.sshsig`:
//!
//! ```text
//! "SSHSIG"  uint32 version (1)
//! string publickey   { string "ssh-ed25519", string key (32 bytes) }
//! string namespace
//! string reserved
//! string hash_algorithm
//! string signature   { string "ssh-ed25519", string signature (64 bytes) }
//! ```
//!
//! What is signed is not the file but
//! `"SSHSIG" || string namespace || string reserved || string hash_algorithm
//! || string H(file)`, so a file of any size is hashed once, in a stream.
//!
//! Only what a release uses is accepted: Ed25519, SHA-512 (the default of
//! `ssh-keygen`), the namespace [`NAMESPACE`], and a key from the list the
//! updater was built with. Everything else is an error that says what was
//! expected.

use std::io::{self, Read};

use ed25519_compact::{PublicKey, Signature, sha512};

/// The namespace a release signature must carry. It keeps a signature made
/// for something else with the same key (a commit, a login) from passing as
/// a release.
const NAMESPACE: &str = "syspilot-update";

/// The keys that may sign a release: the file the repository keeps for
/// `ssh-keygen -Y verify`, compiled in.
const SIGNERS_FILE: &str = include_str!("../../../installer/update-signers");

const MAGIC: &[u8] = b"SSHSIG";
const KEY_TYPE: &str = "ssh-ed25519";
const HASH_ALGORITHM: &str = "sha512";
const ARMOUR_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const ARMOUR_END: &str = "-----END SSH SIGNATURE-----";
/// Longest signature file read. A real one is about 300 bytes.
pub const SIGNATURE_FILE_MAX: u64 = 16 * 1024;

/// An Ed25519 public key.
pub type Key = [u8; 32];
/// A SHA-512 digest.
pub type Digest = [u8; 64];

/// A parsed signature file. Nothing in it is trusted until
/// [`FileSignature::verify`] has passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSignature {
    key: Key,
    namespace: String,
    reserved: Vec<u8>,
    hash_algorithm: String,
    signature: [u8; 64],
}

/// What an error about a signature or a key starts with.
const PROBLEM_LABEL: &str = "(signature)";

fn problem(expected: &str, received: impl std::fmt::Display) -> String {
    format!("{PROBLEM_LABEL}: expected {expected} | received: {received}")
}

/// Decodes standard base64 with padding. White space is skipped, as the
/// armour wraps its lines.
fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count, mut padding) = (0u32, 0u8, 0u8);
    for character in text.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        let value = match character {
            b'A'..=b'Z' => character - b'A',
            b'a'..=b'z' => character - b'a' + 26,
            b'0'..=b'9' => character - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                // Refused here and not after the loop: the count is a `u8`,
                // and 256 of them would read as none.
                if padding == 2 {
                    return Err(problem("at most two base64 padding characters", "more"));
                }
                padding += 1;
                continue;
            }
            other => return Err(problem("base64 text", format!("the byte {other:#04x}"))),
        };
        if padding > 0 {
            return Err(problem("base64 padding only at the end", "data after it"));
        }
        bits = bits << 6 | u32::from(value);
        count += 1;
        if count == 4 {
            bytes.extend_from_slice(&bits.to_be_bytes()[1..]);
            (bits, count) = (0, 0);
        }
    }
    // A last group of two or three characters carries one or two bytes and
    // is padded to four.
    match (count, padding) {
        (0, 0) => {}
        (2, 2) => bytes.push((bits >> 4) as u8),
        (3, 1) => bytes.extend_from_slice(&((bits >> 2) as u16).to_be_bytes()),
        _ => return Err(problem("base64 in groups of four", "a truncated group")),
    }
    Ok(bytes)
}

/// Reads the length-prefixed fields of the SSH wire format.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, count: usize, what: &str) -> Result<&'a [u8], String> {
        if self.0.len() < count {
            return Err(problem(&format!("{count} bytes of {what}"), format!("{}", self.0.len())));
        }
        let (taken, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(taken)
    }

    fn uint32(&mut self, what: &str) -> Result<u32, String> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn string(&mut self, what: &str) -> Result<&'a [u8], String> {
        let length = self.uint32(what)? as usize;
        self.take(length, what)
    }

    fn end(&self, what: &str) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(problem(&format!("the end of {what}"), format!("{} more bytes", self.0.len())))
        }
    }
}

/// Reads a blob made of a key type and one value of `N` bytes: a public key
/// or a signature.
fn typed_value<const N: usize>(blob: &[u8], what: &str) -> Result<[u8; N], String> {
    let mut fields = Fields(blob);
    let kind = fields.string(what)?;
    if kind != KEY_TYPE.as_bytes() {
        let received = String::from_utf8_lossy(kind).into_owned();
        return Err(problem(&format!("an {KEY_TYPE} {what}"), format!("{received:?}")));
    }
    let value = fields.string(what)?;
    fields.end(what)?;
    value
        .try_into()
        .map_err(|_| problem(&format!("{N} bytes of {what}"), format!("{}", value.len())))
}

/// Appends an SSH `string`: a big-endian length, then the bytes.
fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// What the key signs: `"SSHSIG" || string namespace || string reserved ||
/// string hash_algorithm || string H(file)`. Verifying and the test signer
/// build it here, so they cannot drift apart.
fn signed_data(namespace: &str, reserved: &[u8], hash_algorithm: &str, digest: &[u8]) -> Vec<u8> {
    let mut signed = MAGIC.to_vec();
    put_string(&mut signed, namespace.as_bytes());
    put_string(&mut signed, reserved);
    put_string(&mut signed, hash_algorithm.as_bytes());
    put_string(&mut signed, digest);
    signed
}

impl FileSignature {
    /// Parses an armoured signature file.
    pub fn parse(armoured: &str) -> Result<Self, String> {
        let body = armoured
            .trim()
            .strip_prefix(ARMOUR_BEGIN)
            .and_then(|rest| rest.strip_suffix(ARMOUR_END))
            .ok_or_else(|| problem("an SSH signature file", "something else"))?;
        let blob = decode_base64(body)?;
        let mut fields = Fields(&blob);
        if fields.take(MAGIC.len(), "magic")? != MAGIC {
            return Err(problem("the SSHSIG magic", "other bytes"));
        }
        let version = fields.uint32("version")?;
        if version != 1 {
            return Err(problem("version 1", version));
        }
        let key = typed_value(fields.string("public key")?, "public key")?;
        let namespace = String::from_utf8_lossy(fields.string("namespace")?).into_owned();
        let reserved = fields.string("reserved")?.to_vec();
        let hash_algorithm = String::from_utf8_lossy(fields.string("hash algorithm")?).into_owned();
        let signature = typed_value(fields.string("signature")?, "signature")?;
        fields.end("the signature file")?;
        Ok(Self { key, namespace, reserved, hash_algorithm, signature })
    }

    /// Checks what can be checked without the file: that the signature is
    /// of the kind a release carries and names one of `trusted`. A release
    /// whose signature fails this is not offered at all.
    pub fn check_shape(&self, trusted: &[Key]) -> Result<(), String> {
        if self.namespace != NAMESPACE {
            return Err(problem(
                &format!("the namespace {NAMESPACE}"),
                format!("{:?}", self.namespace),
            ));
        }
        if self.hash_algorithm != HASH_ALGORITHM {
            return Err(problem(
                &format!("the hash algorithm {HASH_ALGORITHM}"),
                format!("{:?}", self.hash_algorithm),
            ));
        }
        if !trusted.contains(&self.key) {
            return Err(problem("a key SysPilot releases are signed with", "another key"));
        }
        Ok(())
    }

    /// Verifies that one of `trusted` signed the file whose SHA-512 is
    /// `digest`.
    pub fn verify(&self, trusted: &[Key], digest: &Digest) -> Result<(), String> {
        self.check_shape(trusted)?;
        let signed = signed_data(&self.namespace, &self.reserved, &self.hash_algorithm, digest);
        PublicKey::new(self.key)
            .verify(&signed, &Signature::new(self.signature))
            .map_err(|_| problem("a signature that matches the file", "one that does not"))
    }
}

/// What an error about one line of the signers file starts with.
fn signers_label(line: usize) -> String {
    format!("(installer/update-signers line {line})")
}

/// An error about one line of the signers file, with the line's number.
fn signers_problem(line: usize, expected: &str, received: impl std::fmt::Display) -> String {
    format!("{}: expected {expected} | received: {received}", signers_label(line))
}

/// Moves an error made by [`problem`] (the base64 and key decoding, which
/// the signature file shares) to line `line` of the signers file: the same
/// words under the signers label.
fn on_signers_line(line: usize, error: String) -> String {
    match error.strip_prefix(PROBLEM_LABEL) {
        Some(rest) => format!("{}{rest}", signers_label(line)),
        None => error,
    }
}

/// Splits `text` at every character `is_separator` accepts, except inside
/// double quotes, as OpenSSH reads an allowed-signers line. Empty pieces are
/// dropped. `None` means a quote was never closed.
fn split_outside_quotes(text: &str, is_separator: impl Fn(char) -> bool) -> Option<Vec<&str>> {
    let mut pieces = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (index, character) in text.char_indices() {
        if character == '"' {
            quoted = !quoted;
        } else if !quoted && is_separator(character) {
            pieces.push(&text[start..index]);
            start = index + character.len_utf8();
        }
    }
    if quoted {
        return None;
    }
    pieces.push(&text[start..]);
    pieces.retain(|piece| !piece.is_empty());
    Some(pieces)
}

/// Checks the options field of a signers line. The only option accepted is
/// `namespaces="syspilot-update"`.
///
/// `ssh-keygen -Y verify` honours more (`valid-before`, `valid-after`,
/// `cert-authority`), and a maintainer who retires a key with one of them
/// expects it to stop signing releases. The updater has no clock it trusts
/// and would go on accepting the key, so any other option is an error
/// rather than a silent no-op.
fn check_signer_options(line: usize, options: &str) -> Result<(), String> {
    let options = split_outside_quotes(options, |character| character == ',')
        .ok_or_else(|| signers_problem(line, "a closing quote in the options", options))?;
    let mut namespaces_seen = false;
    for option in options {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        if !name.eq_ignore_ascii_case("namespaces") {
            return Err(signers_problem(
                line,
                "only the namespaces option",
                format!("the option {name}"),
            ));
        }
        if std::mem::replace(&mut namespaces_seen, true) {
            return Err(signers_problem(line, "one namespaces option", "two"));
        }
        let list = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .ok_or_else(|| signers_problem(line, "namespaces=\"syspilot-update\"", option))?;
        let names = split_outside_quotes(list, |character| character == ',')
            .ok_or_else(|| signers_problem(line, "a closing quote in the options", option))?;
        if names.is_empty() || names.iter().any(|name| *name != NAMESPACE) {
            return Err(signers_problem(
                line,
                &format!("the namespaces {NAMESPACE:?} and no other"),
                format!("{list:?}"),
            ));
        }
    }
    Ok(())
}

/// Parses an allowed-signers file. A line is `principals [options] keytype
/// base64 [comment]`. A comment and a line without an `ssh-ed25519` key are
/// skipped. The only option accepted is `namespaces="syspilot-update"` (see
/// [`check_signer_options`]).
fn parse_signers(text: &str) -> Result<Vec<Key>, String> {
    let mut keys = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let (line, number) = (line.trim(), index + 1);
        if line.starts_with('#') {
            continue;
        }
        // Quotes keep a value that holds a space or a comma in one field.
        let fields = split_outside_quotes(line, char::is_whitespace)
            .ok_or_else(|| signers_problem(number, "a closing quote", line))?;
        let (options, key_fields) = match fields.as_slice() {
            [_principals, kind, rest @ ..] if *kind == KEY_TYPE => (None, rest),
            [_principals, options, kind, rest @ ..] if *kind == KEY_TYPE => (Some(*options), rest),
            _ => continue,
        };
        if let Some(options) = options {
            check_signer_options(number, options)?;
        }
        let encoded = key_fields
            .first()
            .ok_or_else(|| signers_problem(number, "a key after ssh-ed25519", "nothing"))?;
        let key = decode_base64(encoded)
            .and_then(|blob| typed_value(&blob, "public key"))
            .map_err(|error| on_signers_line(number, error))?;
        keys.push(key);
    }
    Ok(keys)
}

/// The keys this build accepts a release from.
pub fn trusted_keys() -> Result<Vec<Key>, String> {
    let keys = parse_signers(SIGNERS_FILE)?;
    if keys.is_empty() {
        return Err(problem("at least one release key in this build", "none"));
    }
    Ok(keys)
}

/// The SHA-512 of everything `source` yields.
pub fn digest_of(mut source: impl Read) -> io::Result<Digest> {
    let mut hash = sha512::Hash::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match source.read(&mut buffer)? {
            0 => return Ok(hash.finalize()),
            read => hash.update(&buffer[..read]),
        }
    }
}

#[cfg(test)]
pub mod fixtures {
    //! A signer for tests: makes the signature files `ssh-keygen` would.

    use super::*;
    use ed25519_compact::{KeyPair, Seed};

    /// A key pair that exists only in tests.
    pub struct TestSigner(KeyPair);

    fn encode_base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for chunk in bytes.chunks(3) {
            let mut group = [0u8; 3];
            group[..chunk.len()].copy_from_slice(chunk);
            let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
            for index in 0..4 {
                if index <= chunk.len() {
                    text.push(ALPHABET[(bits >> (18 - 6 * index) & 63) as usize] as char);
                } else {
                    text.push('=');
                }
            }
        }
        text
    }

    impl TestSigner {
        /// The signer whose secret is `seed` repeated.
        pub fn new(seed: u8) -> Self {
            Self(KeyPair::from_seed(Seed::new([seed; 32])))
        }

        /// The public key.
        pub fn key(&self) -> Key {
            *self.0.pk
        }

        /// A signature file over `content`, as `ssh-keygen -Y sign` with
        /// `namespace` and `hash_algorithm` writes it.
        pub fn sign_as(&self, content: &[u8], namespace: &str, hash_algorithm: &str) -> String {
            let digest = sha512::Hash::hash(content);
            let signed = signed_data(namespace, b"", hash_algorithm, &digest);
            let signature = self.0.sk.sign(&signed, None);

            let typed = |value: &[u8]| {
                let mut blob = Vec::new();
                put_string(&mut blob, KEY_TYPE.as_bytes());
                put_string(&mut blob, value);
                blob
            };
            let mut blob = MAGIC.to_vec();
            blob.extend_from_slice(&1u32.to_be_bytes());
            put_string(&mut blob, &typed(&self.key()));
            put_string(&mut blob, namespace.as_bytes());
            put_string(&mut blob, b"");
            put_string(&mut blob, hash_algorithm.as_bytes());
            put_string(&mut blob, &typed(&*signature));
            format!("{ARMOUR_BEGIN}\n{}\n{ARMOUR_END}\n", encode_base64(&blob))
        }

        /// A release signature over `content`.
        pub fn sign(&self, content: &[u8]) -> String {
            self.sign_as(content, NAMESPACE, HASH_ALGORITHM)
        }
    }

    #[test]
    fn the_test_encoder_and_the_decoder_agree_on_every_length() {
        for length in 0..=9usize {
            let bytes: Vec<u8> = (0..length as u8).map(|index| index.wrapping_mul(83)).collect();
            assert_eq!(decode_base64(&encode_base64(&bytes)), Ok(bytes), "{length} bytes");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::TestSigner;
    use super::*;

    /// A file signed with a throwaway key by OpenSSH itself:
    /// `ssh-keygen -Y sign -f key -n syspilot-update sample.txt`.
    const OPENSSH_CONTENT: &[u8] = include_bytes!("../tests/fixtures/sample.txt");
    const OPENSSH_SIGNATURE: &str = include_str!("../tests/fixtures/sample.txt.sig");
    const OPENSSH_SIGNERS: &str = include_str!("../tests/fixtures/signers");

    fn digest(content: &[u8]) -> Digest {
        digest_of(content).unwrap()
    }

    #[test]
    fn the_signed_data_is_the_magic_then_four_length_prefixed_strings() {
        let signed = signed_data("ns", b"", "sha512", &[0xAB; 4]);
        let expected = [
            b"SSHSIG".as_slice(),
            &[0, 0, 0, 2],
            b"ns",
            &[0, 0, 0, 0],
            &[0, 0, 0, 6],
            b"sha512",
            &[0, 0, 0, 4],
            &[0xAB; 4],
        ]
        .concat();
        assert_eq!(signed, expected, "(signed data for namespace ns, empty reserved, sha512)");
    }

    #[test]
    fn a_signature_made_by_openssh_verifies() {
        let trusted = parse_signers(OPENSSH_SIGNERS).unwrap();
        assert_eq!(trusted.len(), 1);
        let signature = FileSignature::parse(OPENSSH_SIGNATURE).unwrap();
        assert_eq!(signature.verify(&trusted, &digest(OPENSSH_CONTENT)), Ok(()));
    }

    #[test]
    fn a_changed_file_does_not_verify() {
        let trusted = parse_signers(OPENSSH_SIGNERS).unwrap();
        let signature = FileSignature::parse(OPENSSH_SIGNATURE).unwrap();
        let mut changed = OPENSSH_CONTENT.to_vec();
        changed[0] ^= 1;
        assert_eq!(
            signature.verify(&trusted, &digest(&changed)).unwrap_err(),
            "(signature): expected a signature that matches the file | received: one that does not"
        );
    }

    #[test]
    fn a_signature_from_a_key_that_is_not_listed_is_refused() {
        let (signer, stranger) = (TestSigner::new(1), TestSigner::new(2));
        let signature = FileSignature::parse(&stranger.sign(b"release")).unwrap();
        assert_eq!(
            signature.verify(&[signer.key()], &digest(b"release")).unwrap_err(),
            "(signature): expected a key SysPilot releases are signed with | received: another key"
        );
        assert_eq!(signature.verify(&[signer.key(), stranger.key()], &digest(b"release")), Ok(()));
    }

    #[test]
    fn a_signature_made_for_something_else_is_refused() {
        let signer = TestSigner::new(1);
        let commit = FileSignature::parse(&signer.sign_as(b"release", "git", "sha512")).unwrap();
        assert_eq!(
            commit.verify(&[signer.key()], &digest(b"release")).unwrap_err(),
            "(signature): expected the namespace syspilot-update | received: \"git\""
        );
        let weaker =
            FileSignature::parse(&signer.sign_as(b"release", NAMESPACE, "sha256")).unwrap();
        assert_eq!(
            weaker.check_shape(&[signer.key()]).unwrap_err(),
            "(signature): expected the hash algorithm sha512 | received: \"sha256\""
        );
    }

    #[test]
    fn a_tampered_signature_does_not_verify() {
        let signer = TestSigner::new(1);
        let mut parsed = FileSignature::parse(&signer.sign(b"release")).unwrap();
        parsed.signature[10] ^= 0x40;
        assert_eq!(
            parsed.verify(&[signer.key()], &digest(b"release")).unwrap_err(),
            "(signature): expected a signature that matches the file | received: one that does not"
        );
    }

    #[test]
    fn files_that_are_not_signatures_say_what_was_expected() {
        let cases = [
            ("", "expected an SSH signature file | received: something else"),
            ("<html>Not Found</html>", "expected an SSH signature file | received: something else"),
            (
                "-----BEGIN SSH SIGNATURE-----\n!!!!\n-----END SSH SIGNATURE-----",
                "expected base64 text | received: the byte 0x21",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\nAAAA\n-----END SSH SIGNATURE-----",
                "expected 6 bytes of magic | received: 3",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAg==\n-----END SSH SIGNATURE-----",
                "expected version 1 | received: 2",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAf////8=\n-----END SSH SIGNATURE-----",
                "expected 4294967295 bytes of public key | received: 0",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                FileSignature::parse(text).unwrap_err(),
                format!("(signature): {expected}"),
                "{text:?}"
            );
        }
    }

    #[test]
    fn base64_is_strict_about_its_shape() {
        assert_eq!(decode_base64("TQ=="), Ok(b"M".to_vec()));
        assert_eq!(decode_base64("TWE="), Ok(b"Ma".to_vec()));
        assert_eq!(decode_base64("TW\r\nFu"), Ok(b"Man".to_vec()));
        let truncated =
            "(signature): expected base64 in groups of four | received: a truncated group";
        let data_after_padding =
            "(signature): expected base64 padding only at the end | received: data after it";
        for (bad, expected) in [
            ("TQ", truncated),
            ("TQ=", truncated),
            ("T", truncated),
            ("TQ==TQ==", data_after_padding),
            ("TW=u", data_after_padding),
            ("TWFu*", "(signature): expected base64 text | received: the byte 0x2a"),
        ] {
            assert_eq!(decode_base64(bad), Err(expected.to_owned()), "(base64 {bad:?})");
        }
        // 256 is where a count kept in a byte comes back to zero.
        let too_many =
            "(signature): expected at most two base64 padding characters | received: more";
        for padding in [3, 4, 256, 258] {
            let bad = format!("TWFu{}", "=".repeat(padding));
            assert_eq!(decode_base64(&bad), Err(too_many.to_owned()), "({padding} padding)");
        }
    }

    #[test]
    fn this_build_carries_at_least_one_release_key() {
        // `trusted_keys` refuses an empty list, so success means one key or
        // more. Compared with `Ok`: a garbled line in the signers file makes
        // both calls the same `Err`, and every check and install would fail.
        let keys = trusted_keys();
        assert!(
            keys.as_ref().is_ok_and(|keys| !keys.is_empty()),
            "(installer/update-signers): expected at least one valid release key | received: {keys:?}"
        );
        // Comments and lines without a key are skipped; a key that is cut
        // short is an error, not a missing key.
        assert_eq!(parse_signers("# nothing\n\nname only\n"), Ok(Vec::new()));
        assert_eq!(
            parse_signers("name ssh-ed25519 AAAA"),
            Err("(installer/update-signers line 1): expected 4 bytes of public key | received: 3"
                .to_owned())
        );
        assert_eq!(
            parse_signers("name ssh-ed25519"),
            Err("(installer/update-signers line 1): expected a key after ssh-ed25519 | received: nothing"
                .to_owned())
        );
    }

    #[test]
    fn a_signers_line_with_a_bad_key_names_its_line() {
        // Cut short: three bytes cannot hold a length.
        assert_eq!(
            parse_signers("# keys\nname ssh-ed25519 AAAA"),
            Err("(installer/update-signers line 2): expected 4 bytes of public key | received: 3"
                .to_owned())
        );
        // Not base64, with options in front of the key type.
        assert_eq!(
            parse_signers("\nname namespaces=\"syspilot-update\" ssh-ed25519 A!AA"),
            Err(
                "(installer/update-signers line 2): expected base64 text | received: the byte 0x21"
                    .to_owned()
            )
        );
    }

    #[test]
    fn only_errors_with_the_signature_label_move_to_a_signers_line() {
        assert_eq!(
            on_signers_line(4, problem("base64 text", "the byte 0x21")),
            "(installer/update-signers line 4): expected base64 text | received: the byte 0x21"
        );
        let other = "something else".to_owned();
        assert_eq!(on_signers_line(4, other.clone()), other);
    }

    #[test]
    fn a_signers_line_that_ends_at_the_key_type_names_its_line() {
        // The principal is `a`, so the line is `a ssh-ed25519`, on line 3.
        assert_eq!(
            parse_signers("# keys\n\na ssh-ed25519"),
            Err("(installer/update-signers line 3): expected a key after ssh-ed25519 | received: nothing"
                .to_owned())
        );
        // With options in front the key type is still the last field.
        assert_eq!(
            parse_signers("a namespaces=\"syspilot-update\" ssh-ed25519\n"),
            Err("(installer/update-signers line 1): expected a key after ssh-ed25519 | received: nothing"
                .to_owned())
        );
    }

    /// The key of `installer/update-signers`, as `ssh-keygen` wrote it.
    const RELEASE_KEY: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIDShkSSYqllPScohTlO1oQEzB0JCQh0xyIB2AsDsHWtq";

    #[test]
    fn the_signers_file_in_the_repository_parses_to_its_key() {
        // The file is compiled in, so a line this parser refuses would make
        // every update check fail; this is where such an edit shows up.
        let expected: Key =
            typed_value(&decode_base64(RELEASE_KEY).unwrap(), "public key").unwrap();
        assert_eq!(
            parse_signers(SIGNERS_FILE),
            Ok(vec![expected]),
            "(installer/update-signers): expected the one release key"
        );
    }

    #[test]
    fn a_signer_with_options_other_than_namespaces_is_refused() {
        // `ssh-keygen -Y verify` stops trusting a key past `valid-before`;
        // the updater would keep trusting it, so the option is an error.
        let line =
            |options: &str| format!("# header\nsyspilot {options} ssh-ed25519 {RELEASE_KEY}");
        for (options, option) in [
            (r#"valid-before="20200101""#, "valid-before"),
            (r#"valid-after="20990101""#, "valid-after"),
            (r#"namespaces="syspilot-update",valid-before="20200101""#, "valid-before"),
            (r#"valid-before="20200101",namespaces="syspilot-update""#, "valid-before"),
            ("cert-authority", "cert-authority"),
            ("cert-authority,namespaces=\"syspilot-update\"", "cert-authority"),
            (r#"no-such-option="x""#, "no-such-option"),
            (r#"VALID-BEFORE="20200101""#, "VALID-BEFORE"),
        ] {
            assert_eq!(
                parse_signers(&line(options)),
                Err(format!(
                    "(installer/update-signers line 2): expected only the namespaces option | \
                     received: the option {option}"
                )),
                "({options})"
            );
        }
    }

    #[test]
    fn a_signer_limited_to_another_namespace_is_refused() {
        let line = |options: &str| format!("syspilot {options} ssh-ed25519 {RELEASE_KEY}");
        // A quoted list keeps its commas in one value: the second name
        // widens the key beyond releases, and a lone `other` never was one.
        for (options, list) in [
            (r#"namespaces="other""#, "other"),
            (r#"namespaces="syspilot-update,other""#, "syspilot-update,other"),
            (r#"namespaces="git,syspilot-update""#, "git,syspilot-update"),
            (r#"namespaces="*""#, "*"),
            (r#"namespaces="!syspilot-update""#, "!syspilot-update"),
            (r#"namespaces="""#, ""),
        ] {
            assert_eq!(
                parse_signers(&line(options)),
                Err(format!(
                    "(installer/update-signers line 1): expected the namespaces \
                     \"syspilot-update\" and no other | received: {list:?}"
                )),
                "({options})"
            );
        }
        assert_eq!(
            parse_signers(&line(r#"namespaces=syspilot-update"#)),
            Err("(installer/update-signers line 1): expected namespaces=\"syspilot-update\" \
                 | received: namespaces=syspilot-update"
                .to_owned())
        );
        assert_eq!(
            parse_signers(&line(r#"namespaces="syspilot-update",namespaces="syspilot-update""#)),
            Err(
                "(installer/update-signers line 1): expected one namespaces option | received: two"
                    .to_owned()
            )
        );
    }

    #[test]
    fn quotes_keep_commas_and_spaces_inside_one_option() {
        // The comma in the quoted value is not an option separator, and the
        // space in it is not a field separator: the option refused is the
        // whole `valid-before`, not a piece of its value.
        let text = format!("syspilot valid-before=\"2020,01 01\" ssh-ed25519 {RELEASE_KEY}");
        assert_eq!(
            parse_signers(&text),
            Err("(installer/update-signers line 1): expected only the namespaces option | \
                 received: the option valid-before"
                .to_owned())
        );
        // The same line without the option reads as the key it carries.
        let accepted =
            format!("syspilot namespaces=\"syspilot-update\" ssh-ed25519 {RELEASE_KEY} a, b");
        assert_eq!(parse_signers(&accepted).map(|keys| keys.len()), Ok(1));
        assert_eq!(
            parse_signers("syspilot namespaces=\"syspilot-update ssh-ed25519 AAAA"),
            Err("(installer/update-signers line 1): expected a closing quote \
                 | received: syspilot namespaces=\"syspilot-update ssh-ed25519 AAAA"
                .to_owned())
        );
    }
}
