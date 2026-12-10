//! Which copy of a droplet the engine takes when the package and the
//! catalogue both have one: a pure join of what discovery found with what
//! [`super::load`] read, with no store and no disk.
//!
//! The rules, in order, for a droplet that both have:
//!
//! 1. a droplet of a local folder that `install` applies wins whatever the
//!    version, as it does over the package;
//! 2. a copy that was only listed (a git cache, a folder read without
//!    `local_apply`) is replaced by the catalogue copy, with a warning;
//! 3. the catalogue copy a record was laid down from (see
//!    [`crate::core::discovery::CatalogLayer::laid_down`]) wins whatever the
//!    version the package ships: that copy is what the machine runs;
//! 4. between the package and the catalogue the highest version wins;
//! 5. at the same version the package wins. When the two `droplet.yaml` are
//!    not the same file, the name goes in [`crate::core::discovery::CatalogLayer::differs`] and the
//!    catalogue copy is dropped with the usual warning that another source
//!    provides the droplet.
//!
//! A droplet of the package is never dropped for a catalogue one but by a
//! higher version or by the one its record was laid down from, and a droplet
//! only the catalogue has is added. A droplet never appears twice in
//! `droplets`: the engine finds a droplet by its name. The copy of the
//! package that a catalogue copy took the place of is kept in
//! [`crate::core::discovery::Discovery::package_copies`], for the resolver to
//! put back when the catalogue copy cannot be resolved.
//!
//! This is for a read of the installed sources, never for a folder read alone
//! as a preview: a preview shows what is in that folder, and nothing else.

use std::cmp::Ordering;
use std::collections::HashSet;

use super::load::Loaded;
use crate::core::discovery::{DiscoveredDroplet, Discovery, Issue, IssueKind};
use crate::core::payload::PayloadAccess;

/// What to do with a catalogue copy of a droplet that was found already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The copy found stays, and the catalogue copy is dropped without a word.
    Keep,
    /// The copy found stays, as that of a local folder does.
    KeepLocal,
    /// The copy found stays though the catalogue has the same version of it
    /// in other bytes.
    KeepDifferent,
    /// The catalogue copy takes the place of the copy found.
    Replace,
    /// The catalogue copy is the one the record was laid down from, so it
    /// takes the place of the copy found at any version.
    ReplaceLaidDown,
    /// The catalogue copy takes the place of a copy that was only listed.
    ReplaceListed,
}

/// Joins the candidates of the catalogue to the droplets found, by the rules
/// of the module. The layer of `found` is replaced by the one that was
/// loaded, completed with the names whose copies differ and cleared of the
/// repair-only names whose catalogue copy did not take effect: the droplet
/// of the package is never held to a repair.
pub fn merge(found: Discovery, loaded: Loaded) -> Discovery {
    let Discovery {
        mut droplets,
        mut issues,
        mut package_copies,
        ..
    } = found;
    let mut layer = loaded.layer;
    let mut taken: HashSet<_> = HashSet::new();
    for candidate in loaded.droplets {
        let name = candidate.droplet.name.clone();
        let Some(at) = droplets.iter().position(|d| d.droplet.name == name) else {
            taken.insert(name);
            droplets.push(candidate);
            continue;
        };
        let laid_down = layer.laid_down.contains(&name);
        match verdict(&droplets[at], &candidate, laid_down) {
            Verdict::Keep => {}
            Verdict::KeepLocal => issues.push(shadowed(&candidate, "local")),
            Verdict::KeepDifferent => {
                issues.push(shadowed(&candidate, &droplets[at].source.label()));
                layer.differs.insert(name);
            }
            Verdict::Replace => {
                taken.insert(name);
                package_copies.push(std::mem::replace(&mut droplets[at], candidate));
            }
            Verdict::ReplaceLaidDown => {
                if same_version(&droplets[at], &candidate) && differs(&droplets[at], &candidate) {
                    layer.differs.insert(name.clone());
                }
                taken.insert(name);
                package_copies.push(std::mem::replace(&mut droplets[at], candidate));
            }
            Verdict::ReplaceListed => {
                issues.push(shadowed(&droplets[at], "catalog"));
                taken.insert(name);
                droplets[at] = candidate;
            }
        }
    }
    layer.repair_only.retain(|name| taken.contains(name));
    layer.laid_down.retain(|name| taken.contains(name));
    Discovery {
        droplets,
        issues,
        catalog: layer,
        package_copies,
    }
}

/// Which copy wins, `current` being the one found already; `laid_down` says
/// the candidate is the copy the record of that droplet was laid down from.
fn verdict(current: &DiscoveredDroplet, candidate: &DiscoveredDroplet, laid_down: bool) -> Verdict {
    if current.is_local_applied() {
        return Verdict::KeepLocal;
    }
    if !current.applies() {
        return Verdict::ReplaceListed;
    }
    if laid_down {
        return Verdict::ReplaceLaidDown;
    }
    let ours = candidate.droplet.version.as_u32();
    let theirs = current.droplet.version.as_u32();
    match ours.cmp(&theirs) {
        Ordering::Greater => Verdict::Replace,
        Ordering::Less => Verdict::Keep,
        Ordering::Equal if differs(current, candidate) => Verdict::KeepDifferent,
        Ordering::Equal => Verdict::Keep,
    }
}

/// Whether two copies are of the same version of the droplet.
fn same_version(a: &DiscoveredDroplet, b: &DiscoveredDroplet) -> bool {
    a.droplet.version == b.droplet.version
}

/// Whether two copies are not the same `droplet.yaml`. A copy that has no
/// access cannot be compared, and is not said to differ.
fn differs(a: &DiscoveredDroplet, b: &DiscoveredDroplet) -> bool {
    let digest = |found: &DiscoveredDroplet| {
        found
            .access
            .as_ref()
            .map(PayloadAccess::yaml_sha256)
            .map(str::to_string)
    };
    match (digest(a), digest(b)) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

/// The warning that `found` is ignored because the source `winner` provides
/// the droplet.
fn shadowed(found: &DiscoveredDroplet, winner: &str) -> Issue {
    Issue {
        path: found.path.clone(),
        kind: IssueKind::Shadowed {
            name: found.droplet.name.to_string(),
            winner: winner.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::build::test_support::yaml;
    use crate::core::discovery::{parse_droplet, CatalogLayer, DropletSource, Severity, Trust};
    use crate::core::types::{DropletName, RepoName};
    use std::fs::File;
    use std::path::PathBuf;

    fn name_of(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    /// A droplet of `source` read from `text`. The access, when there is
    /// one, opens a folder that is never read: the merge only asks whether
    /// it is there and which `droplet.yaml` it was planned from.
    fn made(source: DropletSource, text: &str, access: bool) -> DiscoveredDroplet {
        let path = PathBuf::from(format!("/{}/droplet.yaml", source.label()));
        let (droplet, sha256) = parse_droplet(text.as_bytes().to_vec(), &path).unwrap();
        let access = access.then(|| {
            let folder = File::open(".").unwrap();
            PayloadAccess::new(folder, Trust::root_only(), sha256, droplet.name.clone())
        });
        DiscoveredDroplet {
            droplet,
            path,
            source,
            access,
        }
    }

    fn package(name: &str, version: u32) -> DiscoveredDroplet {
        made(DropletSource::System, &yaml(name, version, &[]), true)
    }

    fn catalog(name: &str, version: u32) -> DiscoveredDroplet {
        made(DropletSource::Catalog, &yaml(name, version, &[]), true)
    }

    /// The same droplet and version in other bytes: a comment at the end.
    fn catalog_edited(name: &str, version: u32) -> DiscoveredDroplet {
        let text = format!("{}# edited\n", yaml(name, version, &[]));
        made(DropletSource::Catalog, &text, true)
    }

    fn found(droplets: Vec<DiscoveredDroplet>) -> Discovery {
        Discovery {
            droplets,
            ..Discovery::default()
        }
    }

    fn loaded(droplets: Vec<DiscoveredDroplet>) -> Loaded {
        Loaded {
            droplets,
            layer: CatalogLayer::default(),
        }
    }

    /// Each droplet kept, as its name, its version and its source.
    fn kept(discovery: &Discovery) -> Vec<(String, u32, String)> {
        discovery
            .droplets
            .iter()
            .map(|d| {
                let version = d.droplet.version.as_u32();
                (d.droplet.name.to_string(), version, d.source.label())
            })
            .collect()
    }

    fn row(name: &str, version: u32, source: &str) -> (String, u32, String) {
        (name.to_string(), version, source.to_string())
    }

    fn shadowed_kind(name: &str, winner: &str) -> IssueKind {
        IssueKind::Shadowed {
            name: name.to_string(),
            winner: winner.to_string(),
        }
    }

    // A droplet only the catalogue has is added after the ones found; the
    // layer that was loaded comes through whole.
    #[test]
    fn test_a_droplet_only_the_catalog_has_is_added() {
        let mut layer = CatalogLayer::default();
        layer.notes.insert(name_of("old"), "withdrawn");
        layer.repair_only.insert(name_of("cam"));
        let from_catalog = Loaded {
            droplets: vec![catalog("cam", 1)],
            layer: layer.clone(),
        };
        let merged = merge(found(vec![package("base", 1)]), from_catalog);
        assert_eq!(
            kept(&merged),
            vec![row("base", 1, "system"), row("cam", 1, "catalog")]
        );
        assert!(merged.issues.is_empty());
        assert_eq!(merged.catalog, layer);
    }

    // With nothing loaded, nothing changes: the droplets and the issues are
    // the ones found, and the layer is empty.
    #[test]
    fn test_nothing_loaded_changes_nothing() {
        let before = Discovery {
            droplets: vec![package("base", 1), package("cam", 2)],
            issues: vec![Issue {
                path: PathBuf::from("/usr/share/hyprnux/droplets/odd"),
                kind: IssueKind::SymlinkSkipped,
            }],
            ..Discovery::default()
        };
        let merged = merge(before.clone(), loaded(Vec::new()));
        assert_eq!(kept(&merged), kept(&before));
        assert_eq!(merged.issues, before.issues);
        assert_eq!(merged.catalog, CatalogLayer::default());
    }

    // Between the package and the catalogue the highest version wins, and the
    // droplet keeps its place in the list.
    #[test]
    fn test_the_higher_version_wins_between_package_and_catalog() {
        let before = found(vec![
            package("base", 1),
            package("cam", 1),
            package("tail", 1),
        ]);
        let merged = merge(before, loaded(vec![catalog("cam", 2)]));
        assert_eq!(
            kept(&merged),
            vec![
                row("base", 1, "system"),
                row("cam", 2, "catalog"),
                row("tail", 1, "system")
            ]
        );
        assert!(merged.issues.is_empty());

        // A catalogue copy of a lower version never takes a package droplet.
        let before = found(vec![package("cam", 3)]);
        let merged = merge(before, loaded(vec![catalog("cam", 2)]));
        assert_eq!(kept(&merged), vec![row("cam", 3, "system")]);
        assert!(merged.issues.is_empty());
    }

    // At the same version the package wins, and when the two files are the
    // same bytes there is nothing to say about it.
    #[test]
    fn test_the_package_wins_a_tie_in_silence_when_the_files_are_the_same() {
        let merged = merge(
            found(vec![package("cam", 2)]),
            loaded(vec![catalog("cam", 2)]),
        );
        assert_eq!(kept(&merged), vec![row("cam", 2, "system")]);
        assert!(merged.issues.is_empty());
        assert!(merged.catalog.differs.is_empty());
    }

    // At the same version with other bytes the package still wins, and the
    // catalogue copy is named as ignored, and as different.
    #[test]
    fn test_a_tie_with_other_bytes_keeps_the_package_and_says_it_differs() {
        let merged = merge(
            found(vec![package("cam", 2)]),
            loaded(vec![catalog_edited("cam", 2)]),
        );
        assert_eq!(kept(&merged), vec![row("cam", 2, "system")]);
        assert_eq!(merged.issues.len(), 1);
        assert_eq!(merged.issues[0].kind, shadowed_kind("cam", "system"));
        assert_eq!(
            merged.issues[0].path,
            PathBuf::from("/catalog/droplet.yaml")
        );
        assert_eq!(merged.issues[0].severity(), Severity::Warning);
        assert_eq!(merged.catalog.differs.len(), 1);
        assert!(merged.catalog.differs.contains(&name_of("cam")));
    }

    // A droplet of an applied local folder wins over the catalogue whatever
    // the version, and the catalogue copy is named as ignored.
    #[test]
    fn test_a_local_applied_folder_wins_whatever_the_version() {
        let local = made(DropletSource::Dir, &yaml("cam", 1, &[]), true);
        assert!(local.is_local_applied());
        let merged = merge(found(vec![local]), loaded(vec![catalog("cam", 9)]));
        assert_eq!(kept(&merged), vec![row("cam", 1, "local")]);
        assert_eq!(merged.issues.len(), 1);
        assert_eq!(merged.issues[0].kind, shadowed_kind("cam", "local"));
        assert!(merged.catalog.differs.is_empty());
    }

    // A copy that is only listed, from a git cache or a folder read without
    // applying it, is never what is installed: the catalogue copy takes its
    // place, and the listed one is named as ignored.
    #[test]
    fn test_a_copy_that_is_only_listed_gives_way_to_the_catalog() {
        let repo = RepoName::new("community".to_string()).unwrap();
        let listed_git = made(DropletSource::Git { repo }, &yaml("cam", 5, &[]), false);
        let merged = merge(found(vec![listed_git]), loaded(vec![catalog("cam", 1)]));
        assert_eq!(kept(&merged), vec![row("cam", 1, "catalog")]);
        assert_eq!(merged.issues.len(), 1);
        assert_eq!(merged.issues[0].kind, shadowed_kind("cam", "catalog"));
        assert_eq!(
            merged.issues[0].path,
            PathBuf::from("/community/droplet.yaml")
        );

        let listed_dir = made(DropletSource::Dir, &yaml("cam", 5, &[]), false);
        assert!(!listed_dir.applies());
        let merged = merge(found(vec![listed_dir]), loaded(vec![catalog("cam", 1)]));
        assert_eq!(kept(&merged), vec![row("cam", 1, "catalog")]);
        assert_eq!(merged.issues[0].kind, shadowed_kind("cam", "catalog"));
    }

    // A droplet is never twice in the result, and each of the catalogue's
    // copies is judged against the one found for its own name.
    #[test]
    fn test_each_name_is_judged_alone_and_never_twice() {
        let before = found(vec![package("a", 1), package("b", 4), package("c", 1)]);
        let candidates = vec![catalog("a", 2), catalog("b", 3), catalog("d", 1)];
        let merged = merge(before, loaded(candidates));
        assert_eq!(
            kept(&merged),
            vec![
                row("a", 2, "catalog"),
                row("b", 4, "system"),
                row("c", 1, "system"),
                row("d", 1, "catalog")
            ]
        );
        assert!(merged.issues.is_empty());
    }

    // A droplet the catalogue may only repair stays marked while its
    // catalogue copy is the one kept; when the package copy wins, the mark is
    // dropped, so that a droplet of the package is never held to a repair.
    #[test]
    fn test_repair_only_marks_survive_only_with_the_catalog_copy() {
        let mut layer = CatalogLayer::default();
        for name in ["new", "newer", "same"] {
            layer.repair_only.insert(name_of(name));
        }
        layer.notes.insert(name_of("same"), "needs-newer-engine");
        let from_catalog = Loaded {
            droplets: vec![catalog("new", 1), catalog("newer", 3), catalog("same", 2)],
            layer,
        };
        let before = found(vec![package("newer", 2), package("same", 2)]);
        let merged = merge(before, from_catalog);
        assert_eq!(
            kept(&merged),
            vec![
                row("newer", 3, "catalog"),
                row("same", 2, "system"),
                row("new", 1, "catalog")
            ]
        );
        assert_eq!(merged.catalog.repair_only.len(), 2);
        assert!(merged.catalog.repair_only.contains(&name_of("new")));
        assert!(merged.catalog.repair_only.contains(&name_of("newer")));
        // The rest of the layer is kept as it was loaded.
        assert_eq!(merged.catalog.notes.len(), 1);
    }

    // The issues discovery found come first and are kept; the merge adds its
    // own after them.
    #[test]
    fn test_the_issues_found_are_kept_before_the_ones_the_merge_adds() {
        let odd = Issue {
            path: PathBuf::from("/usr/share/hyprnux/droplets/odd"),
            kind: IssueKind::SymlinkSkipped,
        };
        let before = Discovery {
            droplets: vec![package("cam", 2)],
            issues: vec![odd.clone()],
            ..Discovery::default()
        };
        let merged = merge(before, loaded(vec![catalog_edited("cam", 2)]));
        assert_eq!(merged.issues.len(), 2);
        assert_eq!(merged.issues[0], odd);
        assert_eq!(merged.issues[1].kind, shadowed_kind("cam", "system"));
    }

    // A copy that has no access cannot be told from another, so it is never
    // said to differ, and the package copy still wins the tie.
    #[test]
    fn test_a_copy_without_access_is_not_said_to_differ() {
        let bare = made(DropletSource::System, &yaml("cam", 2, &[]), false);
        let merged = merge(found(vec![bare]), loaded(vec![catalog_edited("cam", 2)]));
        assert_eq!(kept(&merged), vec![row("cam", 2, "system")]);
        assert!(merged.issues.is_empty());
        assert!(merged.catalog.differs.is_empty());
    }

    // The copy of the package a catalogue copy takes the place of is kept
    // aside, so that the resolver can put it back; a droplet only the
    // catalogue has, and one the package keeps, leave nothing aside.
    #[test]
    fn test_the_package_copy_that_gives_way_is_kept_aside() {
        let before = found(vec![package("cam", 1), package("base", 1)]);
        let merged = merge(before, loaded(vec![catalog("cam", 2), catalog("new", 1)]));
        assert_eq!(merged.package_copies.len(), 1);
        assert_eq!(merged.package_copies[0].droplet.name, name_of("cam"));
        assert_eq!(merged.package_copies[0].droplet.version.as_u32(), 1);
        assert_eq!(merged.package_copies[0].source, DropletSource::System);

        let merged = merge(
            found(vec![package("cam", 3)]),
            loaded(vec![catalog("cam", 2)]),
        );
        assert!(merged.package_copies.is_empty());
    }

    // The catalogue copy a record was laid down from wins over a package copy
    // of a higher or of the same version, which is kept aside; with other
    // bytes at the same version the difference is shown.
    #[test]
    fn test_the_copy_a_record_was_laid_down_from_wins_at_any_version() {
        let mut layer = CatalogLayer::default();
        layer.laid_down.insert(name_of("cam"));
        layer.laid_down.insert(name_of("same"));
        layer.laid_down.insert(name_of("local"));
        let from_catalog = Loaded {
            droplets: vec![
                catalog("cam", 2),
                catalog_edited("same", 2),
                catalog("local", 2),
            ],
            layer,
        };
        let local = made(DropletSource::Dir, &yaml("local", 1, &[]), true);
        let before = found(vec![package("cam", 5), package("same", 2), local]);
        let merged = merge(before, from_catalog);
        assert_eq!(
            kept(&merged),
            vec![
                row("cam", 2, "catalog"),
                row("same", 2, "catalog"),
                row("local", 1, "local")
            ]
        );
        assert_eq!(merged.package_copies.len(), 2);
        // Only the local folder that wins is named as having shadowed a copy.
        assert_eq!(merged.issues.len(), 1);
        assert_eq!(merged.issues[0].kind, shadowed_kind("local", "local"));
        assert_eq!(merged.catalog.differs.len(), 1);
        assert!(merged.catalog.differs.contains(&name_of("same")));
        // The mark survives only where the catalogue copy was taken.
        assert_eq!(merged.catalog.laid_down.len(), 2);
        assert!(!merged.catalog.laid_down.contains(&name_of("local")));
    }
}
