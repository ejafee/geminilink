// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

use policy::{
    ActivityCategory, ActivityLog, ActivityStatus, AppSettings, FolderGrants, SettingsStore,
    SkillError, SkillsConfig,
};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
    junctions: Vec<PathBuf>,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self {
            path,
            junctions: Vec::new(),
        }
    }

    #[cfg(windows)]
    fn create_junction(&mut self, link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .expect("spawn cmd mklink");
        assert!(status.success(), "mklink /J failed for {}", link.display());
        self.junctions.push(link.to_path_buf());
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for j in self.junctions.drain(..).rev() {
            let _ = fs::remove_dir(&j);
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_skill(dir: &Path, content: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("SKILL.md"), content).unwrap();
}

#[test]
fn skill_discovery_duplicates_restart_and_revocation() {
    let tmp = TempDirGuard::new("geminilink-skills");
    let config_path = tmp.path.join("cfg").join("config.json");
    let col_a = tmp.path.join("collection_a");
    let col_b = tmp.path.join("collection_b");

    // Duplicate `obsidian` across two trusted collections.
    write_skill(
        &col_a.join("obsidian"),
        "---\nname: obsidian\ndescription: \"Collection A obsidian\"\n---\n# Obsidian A\n",
    );
    write_skill(
        &col_b.join("group").join("obsidian-alt"),
        "---\r\nname: obsidian\r\ndescription: >-\r\n  Collection B\r\n  obsidian\r\n---\r\n# Obsidian B\r\n",
    );
    // Skill without frontmatter falls back to folder name.
    write_skill(&col_a.join("plain-skill"), "# No frontmatter\n");
    // Depth 3 must be ignored (max depth 2).
    write_skill(
        &col_a.join("l1").join("l2").join("too-deep"),
        "---\nname: too-deep\n---\n",
    );

    let skills = SkillsConfig::load_from(&config_path).unwrap();
    skills.add_trusted_dir(&col_a).unwrap();
    skills.add_trusted_dir(&col_b).unwrap();

    let inv = skills.discover();
    assert_eq!(inv.entries.len(), 3);
    assert!(!inv.entries.iter().any(|e| e.name == "too-deep"));

    assert_eq!(inv.duplicates.len(), 1);
    assert_eq!(inv.duplicates[0].name, "obsidian");
    assert_eq!(inv.duplicates[0].entries.len(), 2);
    assert_eq!(
        inv.duplicates[0].entries[0].description.as_deref(),
        Some("Collection A obsidian")
    );
    assert_eq!(
        inv.duplicates[0].entries[1].description.as_deref(),
        Some("Collection B obsidian")
    );

    let plain = inv
        .entries
        .iter()
        .find(|e| e.name == "plain-skill")
        .unwrap();
    assert_eq!(plain.folder_name, "plain-skill");
    assert_eq!(plain.description, None);

    // Adding a new skill after trust is discovered immediately without re-prompting.
    let added = col_a.join("brand-new");
    write_skill(
        &added,
        "---\nname: brand-new\ndescription: Added later\n---\nhello",
    );
    let inv2 = skills.discover();
    assert!(inv2.entries.iter().any(|e| e.name == "brand-new"));

    // Simulated restart: fresh FolderGrants is empty while reloaded SkillsConfig keeps trust.
    let grants = FolderGrants::new();
    assert!(grants.list().is_empty());
    let reloaded = SkillsConfig::load_from(&config_path).unwrap();
    assert_eq!(reloaded.trusted_dirs().len(), 2);

    let body = reloaded.read_skill_file(&added, "SKILL.md").unwrap();
    assert!(body.contains("Added later"));

    // Reject path traversal, absolute paths, and missing files.
    assert!(matches!(
        reloaded.read_skill_file(&added, "../obsidian/SKILL.md"),
        Err(SkillError::EscapeAttempt(_))
    ));
    assert!(matches!(
        reloaded.read_skill_file(&added, &added.join("SKILL.md").to_string_lossy()),
        Err(SkillError::EscapeAttempt(_))
    ));
    assert!(matches!(
        reloaded.read_skill_file(&added, "does-not-exist.md"),
        Err(SkillError::Io(_))
    ));

    // Removing trusted dir immediately blocks further reads.
    assert!(reloaded.remove_trusted_dir(&col_a).unwrap());
    assert!(matches!(
        reloaded.read_skill_file(&added, "SKILL.md"),
        Err(SkillError::NotTrusted(_))
    ));
}

#[cfg(windows)]
#[test]
fn skill_read_blocks_escaping_junction() {
    let mut tmp = TempDirGuard::new("geminilink-skill-junction");
    let config_path = tmp.path.join("config.json");
    let trusted = tmp.path.join("trusted");
    let outside = tmp.path.join("outside");
    let skill = trusted.join("my-skill");
    fs::create_dir_all(&outside).unwrap();
    write_skill(&skill, "---\nname: my-skill\n---\n");
    fs::write(outside.join("secret.md"), "nope").unwrap();

    let link = skill.join("leak");
    tmp.create_junction(&link, &outside);

    let skills = SkillsConfig::load_from(&config_path).unwrap();
    skills.add_trusted_dir(&trusted).unwrap();

    assert!(matches!(
        skills.read_skill_file(&skill, r"leak\secret.md"),
        Err(SkillError::EscapeAttempt(_))
    ));
    // Also blocked for non-existent path through escaping junction.
    assert!(matches!(
        skills.read_skill_file(&skill, r"leak\missing.md"),
        Err(SkillError::EscapeAttempt(_))
    ));
}

#[test]
fn settings_defaults_and_coexistence_with_skills_config() {
    let tmp = TempDirGuard::new("geminilink-settings");
    let config_path = tmp.path.join("config.json");
    let skill_dir = tmp.path.join("skills");
    fs::create_dir_all(&skill_dir).unwrap();

    // Seed an unknown extra field to ensure preservation.
    fs::write(&config_path, r#"{"future_flag": true}"#).unwrap();

    let settings = SettingsStore::load_from(&config_path).unwrap();
    let skills = SkillsConfig::load_from(&config_path).unwrap();

    let defaults = settings.get();
    assert_eq!(defaults, AppSettings::default());
    assert_eq!(defaults.recovery_retention_days, 7);
    assert_eq!(defaults.recovery_max_mb, 500);
    assert!(defaults.status_only_mode);

    // Concurrent in-memory handles must not clobber each other's section.
    skills.add_trusted_dir(&skill_dir).unwrap();
    settings
        .update(|s| {
            s.recovery_retention_days = 14;
            s.recovery_max_mb = 1024;
            s.status_only_mode = false;
        })
        .unwrap();

    let reloaded_skills = SkillsConfig::load_from(&config_path).unwrap();
    let reloaded_settings = SettingsStore::load_from(&config_path).unwrap();

    assert_eq!(reloaded_skills.trusted_dirs().len(), 1);
    assert_eq!(
        reloaded_settings.get(),
        AppSettings {
            recovery_retention_days: 14,
            recovery_max_mb: 1024,
            status_only_mode: false,
        }
    );

    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["future_flag"], true);
}

#[test]
fn activity_log_bounding_and_sanitization() {
    let log = ActivityLog::with_max_entries(3);
    log.record(ActivityCategory::Connection, ActivityStatus::Ok, "one");
    log.record(ActivityCategory::Approval, ActivityStatus::Allowed, "two");
    log.record(ActivityCategory::File, ActivityStatus::Ok, "three");
    log.record(
        ActivityCategory::Command,
        ActivityStatus::Error,
        "line1\r\nline2\nline3\ttab\x1b[31mred\x00end",
    );

    assert_eq!(log.len(), 3);
    let entries = log.list();
    assert_eq!(entries.len(), 3);
    // Newest first.
    assert_eq!(entries[0].id, 4);
    assert_eq!(entries[1].id, 3);
    assert_eq!(entries[2].id, 2);

    let msg = &entries[0].message;
    assert_eq!(msg, "line1 line2 line3 tab[31mredend");
    assert!(!msg.chars().any(|c| c.is_control()));

    let default_log = ActivityLog::new();
    for i in 0..250 {
        default_log.record(
            ActivityCategory::Skill,
            ActivityStatus::Ok,
            format!("event {i}"),
        );
    }
    assert_eq!(default_log.len(), ActivityLog::DEFAULT_MAX_ENTRIES);
    assert_eq!(default_log.list()[0].message, "event 249");
    assert_eq!(
        default_log.list()[ActivityLog::DEFAULT_MAX_ENTRIES - 1].message,
        "event 50"
    );
}
