//! The ingest engine version: part of every table's mapping hash
//! (`Target::plan`), so changing it rewrites **every table of every region on
//! every target** at the next run (staged per file above `stage_tables` /
//! `stage_bytes`: hours of WAL on the production targets). See
//! `docs/schema.md` ("Engine version and mapping hash").
//!
//! It is not a free-standing constant: [`ENGINE_VERSION`] is the version of
//! the last entry of [`ENGINE_REVISIONS`], and a test pins the engine's
//! behaviour to that entry. The behaviour is the generic conversion on a
//! fixed probe set (`ingest_engine::conversion_probe`: JSON key -> column
//! mapping and every column type x JSON value shape); its SHA-256 must be one
//! of the last revision's `probes`. When a change moves it, the test fails
//! and the author decides:
//!
//! * the stored rows would change and must be rewritten: append a revision
//!   with the next version, the new probe and why (deliberate bump; schedule
//!   the deploy, see the doc);
//! * the stored rows stay correct (an edge no master file has, a refactor):
//!   add the new probe to the last revision's `probes` (no rewrite).
//!
//! Changes the probe cannot see (the write SQL, the staging statements) are
//! decided the same way by hand. A transform of one table's values is not an
//! engine change: it has its own tag (`ingest_engine::table_transform_tag`)
//! and rewrites only that table.

/// One deliberate engine version.
#[derive(Debug, Clone, Copy)]
pub struct EngineRevision {
    /// The value hashed into every mapping hash.
    pub version: &'static str,
    /// Release that introduced it.
    pub since: &'static str,
    /// What changed, i.e. why every table had to be rewritten.
    pub change: &'static str,
    /// SHA-256 (hex) of every `conversion_probe` output accepted as this
    /// version (the first is the one it was introduced with).
    pub probes: &'static [&'static str],
}

/// Every engine version, oldest first. Append only; never edit a released
/// entry's `version` (that would rewrite every table on every target).
pub const ENGINE_REVISIONS: &[EngineRevision] = &[EngineRevision {
    version: "1",
    since: "6.25.0",
    change: "registry-driven ingest: typed values per schema_info.json column type, \
             JSON keys matched to columns without case or underscores (id -> game_id), \
             staged upsert with IS DISTINCT FROM",
    probes: &["2c22a4a9a82ec6026f397203c68546a5e1ea4d25b9058842e26928781b84e81e"],
}];

/// The current engine version: the last revision's.
pub const ENGINE_VERSION: &str = ENGINE_REVISIONS[ENGINE_REVISIONS.len() - 1].version;

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest as _;

    #[test]
    fn engine_version_is_derived_from_the_last_revision() {
        let last = ENGINE_REVISIONS.last().expect("at least one revision");
        assert_eq!(ENGINE_VERSION, last.version);
        // Released entries never change: the first is the value every
        // target was ingested with before the version was derived.
        assert_eq!(
            (ENGINE_REVISIONS[0].version, ENGINE_REVISIONS[0].since),
            ("1", "6.25.0")
        );
        for (i, revision) in ENGINE_REVISIONS.iter().enumerate() {
            assert_eq!(revision.version, (i + 1).to_string(), "{revision:?}");
            assert!(!revision.probes.is_empty(), "{revision:?}");
            assert!(!revision.change.is_empty(), "{revision:?}");
        }
    }

    #[test]
    fn conversion_probe_matches_the_current_revision() {
        let probe = crate::ingest_engine::conversion_probe();
        let digest = hex::encode(sha2::Sha256::digest(probe.as_bytes()));
        let current = ENGINE_REVISIONS[ENGINE_REVISIONS.len() - 1];
        assert!(
            current.probes.contains(&digest.as_str()),
            "the ingest's generic conversion changed (probe sha256 {digest}).\n\
             If stored rows must be rewritten, append an EngineRevision with the next \
             version (rewrites every table on every target: schedule it, docs/schema.md); \
             otherwise add this digest to the probes of version {}.\nProbe:\n{probe}",
            current.version
        );
    }
}
