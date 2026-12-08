//! Checking a signed index against the anchors.
//!
//! The steps, in this order, each refusing before the next one runs:
//!
//! 1. no anchor: nothing can verify anything (`no-anchor`);
//! 2. the size bound, so that no more than an index's worth of bytes is
//!    ever handed to `gpgv`;
//! 3. the detached signature, by `verify_detached` of the toolkit, with
//!    every keyring and every expected pair of every anchor: the signing
//!    pair that `gpgv` reports names the anchor, hence the signer;
//! 4. the index itself ([`parse_index`]): canonical form, `type`, fields;
//! 5. the dates against a `now` the caller gives: this module reads no
//!    clock.
//!
//! Nothing here reads a floor or a store, and nothing is written: the
//! caller decides what a state allows.

use hyprnux_policy::attestation::{verify_detached, GpgvRunner};
use hyprnux_settings_attest::documents::AnchorKey;
use hyprnux_settings_attest::ids::{UnixTime, SKEW_SECONDS};
use hyprnux_settings_attest::verify::SignatureCheck;

use super::anchors::{Anchors, Signer};
use super::index::{parse_index, Index, IndexError, MAX_INDEX_BYTES};

/// What the catalogue is, as a whole: the closed list of states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Signed by an anchor, and within its dates.
    Verified,
    /// Signed, but expired, or the clock went back.
    Stale,
    /// Present, but it does not verify.
    Invalid,
    /// Never admitted: set by the caller that reads the store.
    Absent,
    /// No anchor is installed.
    NoAnchor,
}

impl State {
    /// The state's word: `verified`, `stale`, `invalid`, `absent` or
    /// `no-anchor`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Stale => "stale",
            Self::Invalid => "invalid",
            Self::Absent => "absent",
            Self::NoAnchor => "no-anchor",
        }
    }
}

/// Why a signed index is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// `now` is at or after `expires`.
    Expired,
    /// `issued` is more than five minutes after `now`: the clock went back
    /// since the index was admitted.
    Clock,
}

impl StaleReason {
    /// The reason's word: `expired` or `clock`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Clock => "clock",
        }
    }
}

/// Why an index is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    /// `gpgv` did not accept the signature, or none of the expected pairs
    /// made it.
    Signature,
    /// `gpgv` did not finish in time.
    GpgvTimeout,
    /// The index is over its size bound.
    TooLarge,
    /// The bytes are not canonical JSON.
    NotCanonical,
    /// A field or a rule of the format is broken.
    Malformed,
    /// The `type` is not the catalogue's.
    Type,
}

impl InvalidReason {
    /// The reason's word: `signature`, `gpgv-timeout`, `too-large`,
    /// `not-canonical`, `malformed` or `type`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::GpgvTimeout => "gpgv-timeout",
            Self::TooLarge => "too-large",
            Self::NotCanonical => "not-canonical",
            Self::Malformed => "malformed",
            Self::Type => "type",
        }
    }
}

impl From<&IndexError> for InvalidReason {
    fn from(error: &IndexError) -> Self {
        match error {
            IndexError::TooLarge { .. } => Self::TooLarge,
            IndexError::NotCanonical => Self::NotCanonical,
            IndexError::Malformed(_) => Self::Malformed,
            IndexError::Type { .. } => Self::Type,
        }
    }
}

/// An index whose signature checked, with who signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIndex {
    /// The anchor that lists the signing pair.
    pub signer: Signer,
    /// The pair `gpgv` reported.
    pub key: AnchorKey,
    pub index: Index,
}

/// The outcome of checking one index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// No anchor: nothing was checked.
    NoAnchor,
    /// It does not verify. `detail` is the text for a log, never a rule.
    Invalid {
        reason: InvalidReason,
        detail: String,
    },
    /// Signed and well formed, but out of its dates: its withdrawals still
    /// hold, nothing new enters.
    Stale {
        signed: SignedIndex,
        why: StaleReason,
    },
    /// Signed, well formed and within its dates.
    Verified(SignedIndex),
}

impl Checked {
    /// The state this outcome is.
    pub const fn state(&self) -> State {
        match self {
            Self::NoAnchor => State::NoAnchor,
            Self::Invalid { .. } => State::Invalid,
            Self::Stale { .. } => State::Stale,
            Self::Verified(_) => State::Verified,
        }
    }

    /// The reason word, for the states that have one.
    pub const fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Invalid { reason, .. } => Some(reason.as_str()),
            Self::Stale { why, .. } => Some(why.as_str()),
            Self::NoAnchor | Self::Verified(_) => None,
        }
    }

    /// The signed index, when the signature checked.
    pub const fn signed(&self) -> Option<&SignedIndex> {
        match self {
            Self::Stale { signed, .. } | Self::Verified(signed) => Some(signed),
            Self::NoAnchor | Self::Invalid { .. } => None,
        }
    }
}

fn invalid(reason: InvalidReason, detail: impl Into<String>) -> Checked {
    Checked::Invalid {
        reason,
        detail: detail.into(),
    }
}

/// Why `index` is stale at `now`, when it is. Expiry comes first: an index
/// at or past `expires` is expired whatever its `issued` says.
pub fn stale_reason(index: &Index, now: UnixTime) -> Option<StaleReason> {
    if now.0 >= index.expires.seconds() {
        Some(StaleReason::Expired)
    } else if index.issued.seconds() > now.0.saturating_add(SKEW_SECONDS) {
        Some(StaleReason::Clock)
    } else {
        None
    }
}

/// Checks `index` and its detached signature `signature` against
/// `anchors`, at `now`. `runner` is [`SystemGpgv`] in production.
///
/// [`SystemGpgv`]: hyprnux_policy::attestation::SystemGpgv
pub fn verify_index(
    runner: &dyn GpgvRunner,
    anchors: &Anchors,
    index: &[u8],
    signature: &[u8],
    now: UnixTime,
) -> Checked {
    if anchors.is_empty() {
        return Checked::NoAnchor;
    }
    if index.len() > MAX_INDEX_BYTES {
        return invalid(
            InvalidReason::TooLarge,
            format!("the index is larger than {MAX_INDEX_BYTES} bytes"),
        );
    }
    let (signer, key) = match check_signature(runner, anchors, index, signature) {
        Ok(found) => found,
        Err((reason, detail)) => return invalid(reason, detail),
    };
    let index = match parse_index(index) {
        Ok(index) => index,
        Err(error) => return invalid(InvalidReason::from(&error), error.to_string()),
    };
    let signed = SignedIndex { signer, key, index };
    match stale_reason(&signed.index, now) {
        Some(why) => Checked::Stale { signed, why },
        None => Checked::Verified(signed),
    }
}

/// The signature step: every keyring and every expected pair of every
/// anchor go to `gpgv`; the pair it reports gives the anchor back. The
/// first anchor that lists the pair is the signer, the official one before
/// the local ones. The error is the reason with its detail.
fn check_signature(
    runner: &dyn GpgvRunner,
    anchors: &Anchors,
    index: &[u8],
    signature: &[u8],
) -> Result<(Signer, AnchorKey), (InvalidReason, String)> {
    let keyrings: Vec<&[u8]> = anchors
        .anchors
        .iter()
        .map(|anchor| anchor.keyring.as_slice())
        .collect();
    let expected: Vec<AnchorKey> = anchors
        .anchors
        .iter()
        .flat_map(|anchor| anchor.keys.iter().cloned())
        .collect();
    match verify_detached(runner, index, signature, &keyrings, &expected) {
        SignatureCheck::Verified(facts) => anchors
            .anchors
            .iter()
            .find_map(|anchor| {
                anchor
                    .keys
                    .iter()
                    .find(|key| key.signing == facts.fingerprint && key.primary == facts.primary)
                    .map(|key| (anchor.signer.clone(), key.clone()))
            })
            .ok_or_else(|| {
                (
                    InvalidReason::Signature,
                    "the signing key is listed by no anchor".to_string(),
                )
            }),
        SignatureCheck::TimedOut => Err((
            InvalidReason::GpgvTimeout,
            "gpgv did not finish in time".to_string(),
        )),
        SignatureCheck::Refused(why) => Err((InvalidReason::Signature, why)),
        SignatureCheck::Missing => Err((InvalidReason::Signature, "no signature".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::anchors::Anchor;
    use crate::catalog::index::INDEX_TYPE;
    use hyprnux_policy::attestation::{GpgvError, GpgvOutput, GpgvRequest};
    use hyprnux_settings_attest::documents::LocalAnchorName;
    use hyprnux_settings_attest::ids::{Fingerprint, DAY_SECONDS};
    use hyprnux_settings_attest::{to_canonical, Digest, Timestamp};
    use serde_json::json;
    use std::cell::RefCell;

    const ISSUED: i64 = 1_700_000_000;
    const EXPIRES: i64 = ISSUED + 30 * DAY_SECONDS;
    /// One binary signature packet, as far as the toolkit checks before it
    /// runs `gpgv`.
    const SIGNATURE: [u8; 5] = [0x88, 0x03, 1, 2, 3];

    fn fingerprint(digit: char) -> Fingerprint {
        Fingerprint::parse(&digit.to_string().repeat(40)).unwrap()
    }

    fn key(signing: char, primary: char) -> AnchorKey {
        AnchorKey {
            signing: fingerprint(signing),
            primary: fingerprint(primary),
        }
    }

    /// The official anchor lists (A, B), the local anchor `dev` (C, D).
    fn anchors() -> Anchors {
        Anchors {
            anchors: vec![
                Anchor {
                    signer: Signer::Hyprnux,
                    keyring: b"official-keyring".to_vec(),
                    keys: vec![key('A', 'B')],
                },
                Anchor {
                    signer: Signer::Local(LocalAnchorName::parse("dev").unwrap()),
                    keyring: b"dev-keyring".to_vec(),
                    keys: vec![key('C', 'D')],
                },
            ],
            floor: 0,
            ignored: Vec::new(),
        }
    }

    /// What `gpgv --status-fd` says about a good signature by `signing`.
    fn good_status(signing: char, primary: char) -> Vec<u8> {
        format!(
            "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 0123456789ABCDEF Hyprnux\n\
             [GNUPG:] VALIDSIG {} 2026-12-07 1796000000 0 4 0 22 8 00 {}\n",
            fingerprint(signing),
            fingerprint(primary)
        )
        .into_bytes()
    }

    /// A `gpgv` that gives a fixed answer and remembers what it was asked.
    struct FakeGpgv {
        reply: Result<GpgvOutput, GpgvError>,
        /// For each call, the number of keyrings handed over.
        calls: RefCell<Vec<usize>>,
    }

    impl FakeGpgv {
        fn exits(success: bool, status: Vec<u8>) -> Self {
            let reply = Ok(GpgvOutput { success, status });
            Self {
                reply,
                calls: RefCell::new(Vec::new()),
            }
        }

        fn signed_by(signing: char, primary: char) -> Self {
            Self::exits(true, good_status(signing, primary))
        }

        fn fails_with(error: GpgvError) -> Self {
            Self {
                reply: Err(error),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl GpgvRunner for FakeGpgv {
        fn run(&self, request: &GpgvRequest<'_>) -> Result<GpgvOutput, GpgvError> {
            self.calls.borrow_mut().push(request.keyrings.len());
            self.reply.clone()
        }
    }

    fn at(seconds: i64) -> String {
        Timestamp::from_unix_seconds(seconds).unwrap().to_string()
    }

    fn index_value(issued: i64, expires: i64) -> serde_json::Value {
        json!({
            "type": INDEX_TYPE,
            "serial": issued,
            "issued": at(issued),
            "expires": at(expires),
            "droplets": [{
                "name": "camera-ipu6",
                "versions": [{
                    "version": 1,
                    "format": 1,
                    "editions": ["community"],
                    "published": at(issued),
                    "manifest": Digest::of(b"manifest").to_string(),
                }],
            }],
            "withdrawn": [{"name": "old-thing", "reason": "broken"}],
        })
    }

    fn index_bytes(issued: i64, expires: i64) -> Vec<u8> {
        to_canonical(&index_value(issued, expires)).unwrap()
    }

    fn good_index() -> Vec<u8> {
        index_bytes(ISSUED, EXPIRES)
    }

    fn check(runner: &FakeGpgv, index: &[u8], now: i64) -> Checked {
        verify_index(runner, &anchors(), index, &SIGNATURE, UnixTime(now))
    }

    fn invalid_with(checked: &Checked) -> InvalidReason {
        match checked {
            Checked::Invalid { reason, .. } => *reason,
            other => panic!("not invalid: {other:?}"),
        }
    }

    #[test]
    fn test_official_signing_pair_gives_the_hyprnux_signer() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let checked = check(&runner, &good_index(), ISSUED + 60);
        assert_eq!(checked.state(), State::Verified);
        assert_eq!(checked.reason(), None);
        let Checked::Verified(signed) = &checked else {
            panic!("not verified: {checked:?}");
        };
        assert_eq!(signed.signer, Signer::Hyprnux);
        assert_eq!(signed.key, key('A', 'B'));
        assert_eq!(signed.index.droplets[0].name.as_str(), "camera-ipu6");
        assert_eq!(signed.index.withdrawn.len(), 1);
        assert_eq!(checked.signed(), Some(signed));
    }

    #[test]
    fn test_local_signing_pair_gives_the_local_signer() {
        let runner = FakeGpgv::signed_by('C', 'D');
        let checked = check(&runner, &good_index(), ISSUED + 60);
        let Checked::Verified(signed) = &checked else {
            panic!("not verified: {checked:?}");
        };
        assert_eq!(signed.signer.to_string(), "local:dev");
        assert_eq!(signed.key, key('C', 'D'));
    }

    #[test]
    fn test_every_keyring_goes_to_gpgv_once() {
        let runner = FakeGpgv::signed_by('A', 'B');
        check(&runner, &good_index(), ISSUED + 60);
        assert_eq!(*runner.calls.borrow(), [2]);
    }

    #[test]
    fn test_pair_listed_by_two_anchors_goes_to_the_first() {
        let mut both = anchors();
        both.anchors[1].keys.push(key('A', 'B'));
        let runner = FakeGpgv::signed_by('A', 'B');
        let checked = verify_index(
            &runner,
            &both,
            &good_index(),
            &SIGNATURE,
            UnixTime(ISSUED + 60),
        );
        assert_eq!(checked.signed().unwrap().signer, Signer::Hyprnux);
    }

    #[test]
    fn test_refused_signature_is_invalid_signature() {
        for runner in [
            FakeGpgv::exits(
                false,
                b"[GNUPG:] BADSIG 0123456789ABCDEF Hyprnux\n".to_vec(),
            ),
            FakeGpgv::exits(false, Vec::new()),
            FakeGpgv::exits(true, Vec::new()),
            FakeGpgv::exits(true, b"[GNUPG:] NO_PUBKEY 0123456789ABCDEF\n".to_vec()),
            FakeGpgv::fails_with(GpgvError::Overflow),
            FakeGpgv::fails_with(GpgvError::Launch("no gpgv".to_string())),
        ] {
            let checked = check(&runner, &good_index(), ISSUED + 60);
            assert_eq!(invalid_with(&checked), InvalidReason::Signature);
            assert_eq!(checked.state(), State::Invalid);
            assert_eq!(checked.reason(), Some("signature"));
            assert!(checked.signed().is_none());
        }
    }

    #[test]
    fn test_timed_out_gpgv_is_invalid_gpgv_timeout() {
        let runner = FakeGpgv::fails_with(GpgvError::Timeout);
        let checked = check(&runner, &good_index(), ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::GpgvTimeout);
        assert_eq!(checked.reason(), Some("gpgv-timeout"));
    }

    #[test]
    fn test_unknown_signing_pair_is_invalid_signature() {
        for (signing, primary) in [('E', 'F'), ('A', 'D'), ('C', 'B'), ('B', 'A')] {
            let runner = FakeGpgv::signed_by(signing, primary);
            let checked = check(&runner, &good_index(), ISSUED + 60);
            assert_eq!(invalid_with(&checked), InvalidReason::Signature);
        }
    }

    #[test]
    fn test_signature_that_is_not_one_binary_packet_never_reaches_gpgv() {
        let runner = FakeGpgv::signed_by('A', 'B');
        for signature in [
            &b"-----BEGIN PGP SIGNATURE-----"[..],
            &[],
            &[0x88, 0x03, 1, 2, 3, 0],
        ] {
            let checked = verify_index(
                &runner,
                &anchors(),
                &good_index(),
                signature,
                UnixTime(ISSUED + 60),
            );
            assert_eq!(invalid_with(&checked), InvalidReason::Signature);
        }
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn test_no_anchor_checks_nothing() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let none = Anchors::default();
        let checked = verify_index(
            &runner,
            &none,
            &good_index(),
            &SIGNATURE,
            UnixTime(ISSUED + 60),
        );
        assert_eq!(checked, Checked::NoAnchor);
        assert_eq!(checked.state(), State::NoAnchor);
        assert_eq!(checked.reason(), None);
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn test_index_over_the_bound_is_too_large_and_never_reaches_gpgv() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let big = vec![b'{'; MAX_INDEX_BYTES + 1];
        let checked = check(&runner, &big, ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::TooLarge);
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn test_signed_bytes_that_are_no_index_give_the_index_reasons() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let pretty = serde_json::to_vec_pretty(&index_value(ISSUED, EXPIRES)).unwrap();
        let checked = check(&runner, &pretty, ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::NotCanonical);

        let mut wrong = index_value(ISSUED, EXPIRES);
        wrong["type"] = json!("org.hyprnux.droplet.catalog/2");
        let checked = check(&runner, &to_canonical(&wrong).unwrap(), ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::Type);

        let mut extra = index_value(ISSUED, EXPIRES);
        extra["extra"] = json!(1);
        let checked = check(&runner, &to_canonical(&extra).unwrap(), ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::Malformed);

        let checked = check(&runner, b"not json", ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::Malformed);
    }

    #[test]
    fn test_signature_is_judged_before_the_index() {
        let runner = FakeGpgv::exits(false, Vec::new());
        let checked = check(&runner, b"not json", ISSUED + 60);
        assert_eq!(invalid_with(&checked), InvalidReason::Signature);
    }

    #[test]
    fn test_index_is_stale_at_or_after_expires() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let fresh = check(&runner, &good_index(), EXPIRES - 1);
        assert_eq!(fresh.state(), State::Verified);
        for now in [EXPIRES, EXPIRES + 1, EXPIRES + 365 * DAY_SECONDS] {
            let checked = check(&runner, &good_index(), now);
            assert_eq!(checked.state(), State::Stale, "{now}");
            assert_eq!(checked.reason(), Some("expired"), "{now}");
        }
    }

    #[test]
    fn test_stale_index_keeps_what_it_signed() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let checked = check(&runner, &good_index(), EXPIRES);
        let Checked::Stale { signed, why } = &checked else {
            panic!("not stale: {checked:?}");
        };
        assert_eq!(*why, StaleReason::Expired);
        assert_eq!(signed.signer, Signer::Hyprnux);
        assert_eq!(signed.index.withdrawn[0].name.as_str(), "old-thing");
        assert_eq!(checked.signed(), Some(signed));
    }

    #[test]
    fn test_issued_more_than_five_minutes_after_now_is_clock() {
        let runner = FakeGpgv::signed_by('A', 'B');
        let ok = check(&runner, &good_index(), ISSUED - SKEW_SECONDS);
        assert_eq!(ok.state(), State::Verified);
        for now in [ISSUED - SKEW_SECONDS - 1, ISSUED - DAY_SECONDS, 0] {
            let checked = check(&runner, &good_index(), now);
            assert_eq!(checked.state(), State::Stale, "{now}");
            assert_eq!(checked.reason(), Some("clock"), "{now}");
            assert!(checked.signed().is_some());
        }
    }

    #[test]
    fn test_stale_reason_at_the_edges_of_time() {
        let index = parse_index(&good_index()).unwrap();
        assert_eq!(
            stale_reason(&index, UnixTime(EXPIRES)),
            Some(StaleReason::Expired)
        );
        assert_eq!(stale_reason(&index, UnixTime(ISSUED)), None);
        assert_eq!(
            stale_reason(&index, UnixTime(i64::MAX)),
            Some(StaleReason::Expired)
        );
        assert_eq!(
            stale_reason(&index, UnixTime(i64::MIN)),
            Some(StaleReason::Clock)
        );
    }

    #[test]
    fn test_state_and_reason_words_are_the_closed_vocabulary() {
        let states = [
            State::Verified,
            State::Stale,
            State::Invalid,
            State::Absent,
            State::NoAnchor,
        ]
        .map(State::as_str);
        assert_eq!(
            states,
            ["verified", "stale", "invalid", "absent", "no-anchor"]
        );
        let stale = [StaleReason::Expired, StaleReason::Clock].map(StaleReason::as_str);
        assert_eq!(stale, ["expired", "clock"]);
        let invalid = [
            InvalidReason::Signature,
            InvalidReason::GpgvTimeout,
            InvalidReason::TooLarge,
            InvalidReason::NotCanonical,
            InvalidReason::Malformed,
            InvalidReason::Type,
        ]
        .map(InvalidReason::as_str);
        assert_eq!(
            invalid,
            [
                "signature",
                "gpgv-timeout",
                "too-large",
                "not-canonical",
                "malformed",
                "type"
            ]
        );
    }

    #[test]
    fn test_index_error_reasons_map_to_the_same_words() {
        let errors = [
            IndexError::TooLarge {
                what: "index",
                max: 1,
            },
            IndexError::NotCanonical,
            IndexError::Malformed(String::new()),
            IndexError::Type {
                expected: INDEX_TYPE,
                found: None,
            },
        ];
        for error in &errors {
            assert_eq!(InvalidReason::from(error).as_str(), error.reason());
        }
    }
}
