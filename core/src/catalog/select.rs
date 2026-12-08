//! Which version of a droplet a machine takes from the catalogue.
//!
//! For one droplet, the highest version that
//!
//! - is published for the machine's edition,
//! - asks for a `droplet.yaml` format this engine reads
//!   ([`DROPLET_FORMAT`]) at most, and
//! - no withdrawal hits.
//!
//! The withdrawals come as one merged list: the caller joins the ones of the
//! verified index, the ones it kept from an earlier admission and the ones
//! shipped with the droplets. A withdrawal only ever takes a version away:
//! merging more of them can never make a version eligible.
//!
//! The versions that were passed over on the way down are reported with
//! their reason, so that a version of a higher format shows as needing a
//! newer engine rather than as missing.

use std::cmp::Reverse;

use super::index::{IndexDroplet, VersionEntry, Withdrawal};
use crate::core::droplet::DROPLET_FORMAT;
use crate::core::edition::Edition;
use crate::core::types::DropletName;

/// Why a version was passed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip<'a> {
    /// It is not published for the machine's edition.
    NotInEdition,
    /// Its `droplet.yaml` is of a higher format than this engine reads.
    NeedsNewerEngine,
    /// A withdrawal hits it.
    Withdrawn(&'a Withdrawal),
}

impl Skip<'_> {
    /// The reason's word: `not-in-edition`, `needs-newer-engine` or
    /// `withdrawn`.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotInEdition => "not-in-edition",
            Self::NeedsNewerEngine => "needs-newer-engine",
            Self::Withdrawn(_) => "withdrawn",
        }
    }
}

/// A version that was passed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skipped<'a> {
    pub version: u32,
    pub why: Skip<'a>,
}

/// What the selection found for one droplet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection<'a> {
    /// The version taken, when there is one.
    pub chosen: Option<&'a VersionEntry>,
    /// The versions above it that were passed over, highest first; every
    /// version when none was chosen.
    pub skipped: Vec<Skipped<'a>>,
}

/// The first withdrawal of `withdrawals` that hits `version` of `name`.
pub fn withdrawal_hitting<'a>(
    withdrawals: &'a [Withdrawal],
    name: &DropletName,
    version: u32,
) -> Option<&'a Withdrawal> {
    withdrawals
        .iter()
        .find(|withdrawal| withdrawal.hits(name, version))
}

/// Selects the version of `droplet` that a machine of `edition` takes. A
/// version in more than one way ineligible is reported for the first
/// reason of: edition, format, withdrawal.
pub fn select_version<'a>(
    droplet: &'a IndexDroplet,
    edition: Edition,
    withdrawals: &'a [Withdrawal],
) -> Selection<'a> {
    // Whatever order the entries are in, the highest version comes first.
    let mut descending: Vec<&VersionEntry> = droplet.versions.iter().collect();
    descending.sort_by_key(|entry| Reverse(entry.version));
    let mut skipped = Vec::new();
    for entry in descending {
        let why = if !entry.editions.contains(&edition) {
            Some(Skip::NotInEdition)
        } else if entry.format > DROPLET_FORMAT {
            Some(Skip::NeedsNewerEngine)
        } else {
            withdrawal_hitting(withdrawals, &droplet.name, entry.version).map(Skip::Withdrawn)
        };
        match why {
            Some(why) => skipped.push(Skipped {
                version: entry.version,
                why,
            }),
            None => {
                return Selection {
                    chosen: Some(entry),
                    skipped,
                }
            }
        }
    }
    Selection {
        chosen: None,
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::index::WithdrawalReason;
    use hyprnux_settings_attest::{Digest, Timestamp};

    const ALL: [Edition; 3] = Edition::ALL;

    fn name(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    fn entry(version: u32, format: u32, editions: &[Edition]) -> VersionEntry {
        VersionEntry {
            version,
            format,
            editions: editions.to_vec(),
            published: Timestamp::from_unix_seconds(1_700_000_000).unwrap(),
            manifest: Digest::of(version.to_string().as_bytes()),
        }
    }

    fn droplet(versions: Vec<VersionEntry>) -> IndexDroplet {
        IndexDroplet {
            name: name("camera-ipu6"),
            versions,
        }
    }

    fn withdrawal(droplet: &str, below: Option<u32>) -> Withdrawal {
        Withdrawal {
            name: name(droplet),
            below,
            reason: WithdrawalReason::Vulnerable,
            note: Some("Withdrawn for the test.".to_string()),
            replaced_by: None,
        }
    }

    fn chosen(selection: &Selection<'_>) -> Option<u32> {
        selection.chosen.map(|entry| entry.version)
    }

    fn skips(selection: &Selection<'_>) -> Vec<(u32, &'static str)> {
        selection
            .skipped
            .iter()
            .map(|skipped| (skipped.version, skipped.why.as_str()))
            .collect()
    }

    #[test]
    fn test_highest_version_wins() {
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &ALL),
            entry(3, 1, &ALL),
        ]);
        let selection = select_version(&droplet, Edition::Community, &[]);
        assert_eq!(chosen(&selection), Some(3));
        assert!(selection.skipped.is_empty());
    }

    #[test]
    fn test_order_of_the_entries_does_not_matter() {
        let droplet = droplet(vec![
            entry(2, 1, &ALL),
            entry(4, 1, &ALL),
            entry(1, 1, &ALL),
            entry(3, 1, &ALL),
        ]);
        let selection = select_version(&droplet, Edition::Pro, &[]);
        assert_eq!(chosen(&selection), Some(4));
    }

    #[test]
    fn test_version_must_be_published_for_the_edition() {
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &[Edition::Pro, Edition::Enterprise]),
            entry(3, 1, &[Edition::Community]),
        ]);
        let community = select_version(&droplet, Edition::Community, &[]);
        assert_eq!(chosen(&community), Some(3));
        let pro = select_version(&droplet, Edition::Pro, &[]);
        assert_eq!(chosen(&pro), Some(2));
        assert_eq!(skips(&pro), [(3, "not-in-edition")]);
        let enterprise = select_version(&droplet, Edition::Enterprise, &[]);
        assert_eq!(chosen(&enterprise), Some(2));
    }

    #[test]
    fn test_no_version_for_the_edition_selects_nothing() {
        let droplet = droplet(vec![
            entry(1, 1, &[Edition::Community]),
            entry(2, 1, &[Edition::Community]),
        ]);
        let selection = select_version(&droplet, Edition::Enterprise, &[]);
        assert_eq!(chosen(&selection), None);
        assert_eq!(
            skips(&selection),
            [(2, "not-in-edition"), (1, "not-in-edition")]
        );
    }

    #[test]
    fn test_droplet_without_versions_selects_nothing() {
        let empty = droplet(Vec::new());
        let selection = select_version(&empty, Edition::Community, &[]);
        assert_eq!(chosen(&selection), None);
        assert!(selection.skipped.is_empty());
    }

    #[test]
    fn test_version_of_a_higher_format_needs_a_newer_engine() {
        let newer = DROPLET_FORMAT + 1;
        let droplet = droplet(vec![
            entry(1, DROPLET_FORMAT, &ALL),
            entry(2, DROPLET_FORMAT, &ALL),
            entry(3, newer, &ALL),
        ]);
        let selection = select_version(&droplet, Edition::Community, &[]);
        assert_eq!(chosen(&selection), Some(2));
        assert_eq!(skips(&selection), [(3, "needs-newer-engine")]);

        let only_newer = droplet_of_formats(&[newer, newer + 1]);
        let selection = select_version(&only_newer, Edition::Community, &[]);
        assert_eq!(chosen(&selection), None);
        assert_eq!(
            skips(&selection),
            [(2, "needs-newer-engine"), (1, "needs-newer-engine")]
        );
    }

    fn droplet_of_formats(formats: &[u32]) -> IndexDroplet {
        let versions = (1..)
            .zip(formats)
            .map(|(version, format)| entry(version, *format, &ALL))
            .collect();
        droplet(versions)
    }

    #[test]
    fn test_format_of_the_engine_is_accepted() {
        let droplet = droplet(vec![entry(1, 0, &ALL), entry(2, DROPLET_FORMAT, &ALL)]);
        let selection = select_version(&droplet, Edition::Community, &[]);
        assert_eq!(chosen(&selection), Some(2));
    }

    #[test]
    fn test_withdrawal_without_below_hits_every_version() {
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &ALL),
            entry(9, 1, &ALL),
        ]);
        let withdrawals = [withdrawal("camera-ipu6", None)];
        let selection = select_version(&droplet, Edition::Community, &withdrawals);
        assert_eq!(chosen(&selection), None);
        assert_eq!(
            skips(&selection),
            [(9, "withdrawn"), (2, "withdrawn"), (1, "withdrawn")]
        );
        let Skip::Withdrawn(hit) = selection.skipped[0].why else {
            panic!("not withdrawn");
        };
        assert_eq!(hit.reason, WithdrawalReason::Vulnerable);
        assert_eq!(hit.note.as_deref(), Some("Withdrawn for the test."));
    }

    #[test]
    fn test_withdrawal_with_below_hits_the_versions_under_it() {
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &ALL),
            entry(3, 1, &ALL),
        ]);
        let under_three = [withdrawal("camera-ipu6", Some(3))];
        let selection = select_version(&droplet, Edition::Community, &under_three);
        assert_eq!(chosen(&selection), Some(3), "the version at below is kept");
        assert!(selection.skipped.is_empty());

        let under_four = [withdrawal("camera-ipu6", Some(4))];
        let selection = select_version(&droplet, Edition::Community, &under_four);
        assert_eq!(chosen(&selection), None);
        assert_eq!(skips(&selection).len(), 3);

        let under_one = [withdrawal("camera-ipu6", Some(1))];
        let selection = select_version(&droplet, Edition::Community, &under_one);
        assert_eq!(chosen(&selection), Some(3));
    }

    #[test]
    fn test_withdrawal_of_another_droplet_changes_nothing() {
        let droplet = droplet(vec![entry(1, 1, &ALL), entry(2, 1, &ALL)]);
        let withdrawals = [
            withdrawal("wifi-fix", None),
            withdrawal("camera-ipu6-extra", None),
        ];
        let selection = select_version(&droplet, Edition::Community, &withdrawals);
        assert_eq!(chosen(&selection), Some(2));
    }

    #[test]
    fn test_reasons_are_given_in_the_order_edition_format_withdrawal() {
        let newer = DROPLET_FORMAT + 1;
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &[Edition::Pro]),
            entry(3, 1, &ALL),
            entry(4, newer, &ALL),
            entry(5, newer, &[Edition::Pro]),
        ]);
        let withdrawals = [withdrawal("camera-ipu6", Some(4))];
        let selection = select_version(&droplet, Edition::Community, &withdrawals);
        assert_eq!(chosen(&selection), None);
        assert_eq!(
            skips(&selection),
            [
                (5, "not-in-edition"),
                (4, "needs-newer-engine"),
                (3, "withdrawn"),
                (2, "not-in-edition"),
                (1, "withdrawn")
            ]
        );
    }

    #[test]
    fn test_first_eligible_version_stops_the_walk() {
        let newer = DROPLET_FORMAT + 1;
        let droplet = droplet(vec![
            entry(1, 1, &ALL),
            entry(2, 1, &ALL),
            entry(3, newer, &ALL),
        ]);
        let withdrawals = [withdrawal("camera-ipu6", Some(2))];
        let selection = select_version(&droplet, Edition::Community, &withdrawals);
        assert_eq!(chosen(&selection), Some(2));
        assert_eq!(skips(&selection), [(3, "needs-newer-engine")]);
    }

    #[test]
    fn test_withdrawal_hitting_names_the_withdrawal() {
        let list = [
            withdrawal("a-one", Some(3)),
            withdrawal("camera-ipu6", None),
        ];
        let camera = name("camera-ipu6");
        let hit = withdrawal_hitting(&list, &camera, 7).unwrap();
        assert_eq!(hit.name, camera);
        assert!(withdrawal_hitting(&list, &name("a-one"), 3).is_none());
        assert!(withdrawal_hitting(&list, &name("a-one"), 2).is_some());
        assert!(withdrawal_hitting(&[], &camera, 1).is_none());
    }

    #[test]
    fn test_skip_words() {
        let w = withdrawal("x", None);
        let words = [
            Skip::NotInEdition,
            Skip::NeedsNewerEngine,
            Skip::Withdrawn(&w),
        ]
        .map(|skip| skip.as_str());
        assert_eq!(words, ["not-in-edition", "needs-newer-engine", "withdrawn"]);
    }
}
