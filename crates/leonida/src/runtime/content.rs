//! The nudity filter: built from `Output/content-blocklist.json` when nudity is set to block, and installed where the
//! D3D12 layer finds it. Only nudity is ever filtered; gore and violence are not touched.

use anyhow::{Context, Result, bail};
use content_filter::global::install;
use content_filter::{Blocklist, ContentFilter, ContentSettings, NudityMode};

use super::plan::RuntimePlan;

/// The filter the plan asks for and a line to print about it.
pub fn build(plan: &RuntimePlan) -> Result<(ContentFilter, String)> {
    if !plan.block_nudity {
        return Ok((
            ContentFilter::disabled(),
            "nudity filter off (nudity is allowed)".to_string(),
        ));
    }
    if !plan.blocklist.is_file() {
        bail!(
            "nudity is set to block, but {} does not exist. Make it with `leonida content scan`, or set nudity = \"allow\" in leonida.toml",
            plan.blocklist.display()
        );
    }
    let list = Blocklist::load(&plan.blocklist)
        .with_context(|| format!("reading the nudity blocklist {}", plan.blocklist.display()))?;
    let filter = ContentFilter::new(
        ContentSettings {
            nudity: NudityMode::Block,
        },
        &list,
    );
    if !filter.is_active() {
        bail!(
            "nudity is set to block, but {} has no entries, so nothing would be hidden. Make it again with `leonida content scan`, or set nudity = \"allow\" in leonida.toml",
            plan.blocklist.display()
        );
    }
    if !filter.can_match() {
        bail!(
            "nudity is set to block, but {} lists {} resources and no content hashes, and the running game gives the filter only bytes to recognise them by, so nothing would be hidden. Make it again with `leonida content scan` (with levels.rpf if the default archives found none), or set nudity = \"allow\" in leonida.toml",
            plan.blocklist.display(),
            list.entries.len()
        );
    }
    let hashes: usize = list.entries.iter().map(|entry| entry.content.len()).sum();
    let line = format!(
        "nudity filter on, {} resources blocked ({} content hashes), {} catalogue rules",
        list.entries.len(),
        hashes,
        list.catalogue_rules.len()
    );
    Ok((filter, line))
}

/// Builds the filter and installs it for the D3D12 layer, which finds it with `content_filter::global::get`.
pub fn configure(plan: &RuntimePlan) -> Result<String> {
    let (filter, line) = build(plan)?;
    if install(filter).is_err() {
        bail!("a content filter is already installed in this process");
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use content_filter::Replacement;
    use content_filter::blocklist::{BlockEntry, ResourceKind};
    use content_filter::names::Category;

    use super::*;
    use crate::cli::RunArgs;
    use crate::runtime::plan::Settings;

    fn plan_in(home: &Path, block: bool) -> RuntimePlan {
        let args = RunArgs {
            game: None,
            file: None,
            dry_run: false,
            start_the_game: true,
            all: false,
            trace: false,
            output: Some(home.join("Output")),
            config: home.join("Config"),
            frame_limit: None,
        };
        let mut settings = Settings::default();
        settings.general.content.nudity = if block {
            config::Nudity::Block
        } else {
            config::Nudity::Allow
        };
        RuntimePlan::from(&args, &settings, &home.join("Game")).unwrap()
    }

    fn entry() -> BlockEntry {
        let mut entry = bare_entry();
        entry
            .content
            .push(content_filter::blocklist::ContentRecord {
                hash: content_filter::hash::ContentHash::of(b"a blocked page"),
                len: 14,
            });
        entry
    }

    fn bare_entry() -> BlockEntry {
        BlockEntry {
            kind: ResourceKind::Drawable,
            category: Category::Genitals,
            name: Some("bodygenitalsgen_fr1_008_regular_ws00_full".into()),
            name_hash32: Some(0x1234_5678),
            keys64: vec![0x1111_2222_3333_4444],
            content: Vec::new(),
            replacement: Replacement::Hide,
        }
    }

    #[test]
    fn allowed_nudity_needs_no_blocklist() {
        let home = tempfile::tempdir().unwrap();
        let (filter, line) = build(&plan_in(home.path(), false)).unwrap();
        assert!(!filter.is_active());
        assert!(line.contains("off"), "{line}");
    }

    #[test]
    fn blocked_nudity_without_a_blocklist_stops_with_the_command_to_make_one() {
        let home = tempfile::tempdir().unwrap();
        let error = build(&plan_in(home.path(), true))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("content-blocklist.json"), "{error}");
        assert!(error.contains("leonida content scan"), "{error}");
    }

    #[test]
    fn a_blocklist_with_entries_makes_an_active_filter() {
        let home = tempfile::tempdir().unwrap();
        let plan = plan_in(home.path(), true);
        let mut list = Blocklist::new("1.0.2.1");
        list.entries.push(entry());
        list.save(&plan.blocklist).unwrap();
        let (filter, line) = build(&plan).unwrap();
        assert!(filter.is_active());
        assert!(
            line.contains("1 resources blocked (1 content hashes)"),
            "{line}"
        );
    }

    #[test]
    fn a_blocklist_that_lists_names_but_no_content_stops_the_run() {
        let home = tempfile::tempdir().unwrap();
        let plan = plan_in(home.path(), true);
        let mut list = Blocklist::new("1.0.2.1");
        list.entries.push(bare_entry());
        list.save(&plan.blocklist).unwrap();
        let error = build(&plan).err().unwrap().to_string();
        assert!(error.contains("no content hashes"), "{error}");
        assert!(error.contains("leonida content scan"), "{error}");
    }

    #[test]
    fn an_empty_or_broken_blocklist_stops_the_run() {
        let home = tempfile::tempdir().unwrap();
        let plan = plan_in(home.path(), true);
        Blocklist::new("1.0.2.1").save(&plan.blocklist).unwrap();
        let error = build(&plan).err().unwrap().to_string();
        assert!(error.contains("no entries"), "{error}");
        assert!(error.contains("leonida content scan"), "{error}");
        std::fs::write(&plan.blocklist, "{ not json").unwrap();
        let error = build(&plan).err().unwrap();
        assert!(
            format!("{error:#}").contains("content-blocklist.json"),
            "{error:#}"
        );
    }
}
