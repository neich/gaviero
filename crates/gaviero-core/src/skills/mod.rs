//! Authorable skill templates for turn-scoped prompt injection.

pub mod catalog;
pub mod emit;
pub mod frontmatter;
mod scripts_check;
pub mod template;

use std::path::{Path, PathBuf};

use crate::memory::scope::SCOPE_REPO;

pub use catalog::SkillCatalog;
pub use template::substitute;

/// A loaded skill markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub arguments: Vec<String>,
    pub argument_hint: Option<String>,
    pub body: String,
    pub scope_level: i32,
    pub source_path: PathBuf,
    /// Opt-in path globs. Empty = never auto-attach; only `$name` invokes.
    pub paths: Vec<String>,
}

/// A skill resolved and rendered for a single chat turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkill {
    pub name: String,
    pub scope_level: i32,
    pub rendered_body: String,
    /// The skill's folder when it holds more than `SKILL.md`
    /// ([`Skill::resource_folder`]); the prompt names it so the paths the
    /// body mentions resolve.
    pub folder: Option<PathBuf>,
}

/// Non-fatal warning emitted while loading or resolving skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillWarning {
    pub name: String,
    pub message: String,
}

/// `SkillWarning::name` when a configured `skills.extraRoots` path is
/// missing, unreadable, or not an array.
pub const EXTRA_ROOT_WARNING_NAME: &str = "skills.extraRoots";

impl Skill {
    pub fn render(&self, args: &[String], raw_arguments: &str) -> String {
        template::substitute(&self.body, args, raw_arguments, &self.arguments)
    }

    /// This skill rendered for one turn.
    pub fn for_turn(&self, args: &[String], raw_arguments: &str) -> ResolvedSkill {
        ResolvedSkill {
            name: self.name.clone(),
            scope_level: self.scope_level,
            rendered_body: self.render(args, raw_arguments),
            folder: self.resource_folder(),
        }
    }

    /// The folder holding `SKILL.md` when it also holds other entries
    /// (scripts, references, assets), else `None`.
    pub fn resource_folder(&self) -> Option<PathBuf> {
        let folder = self.source_path.parent()?;
        let has_more = std::fs::read_dir(folder).ok()?.flatten().any(|entry| {
            !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
        });
        has_more.then(|| folder.to_path_buf())
    }
}

/// Valid skill name charset (folder name under `*/.gaviero/skills/`).
pub fn valid_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Skill name from a `…/<name>/SKILL.md` path (`SKILL.md` in any case).
pub fn skill_name_from_path(path: &Path) -> Option<&str> {
    if !path
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|f| f.eq_ignore_ascii_case("SKILL.md"))
    {
        return None;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
}

/// Parse a skill from disk contents. `path` must be `…/<name>/SKILL.md`.
pub fn parse_skill(path: &Path, contents: &str) -> Result<Skill, SkillWarning> {
    let stem = skill_name_from_path(path).unwrap_or("?");
    let warn = |message: &str| SkillWarning {
        name: stem.to_string(),
        message: message.to_string(),
    };

    if skill_name_from_path(path).is_none() {
        return Err(warn(
            "skill definition must be SKILL.md inside a named folder",
        ));
    }

    if !valid_stem(stem) {
        return Err(warn("invalid skill name charset"));
    }

    let (fm_opt, body) = frontmatter::split_frontmatter(contents);
    let fm_map = fm_opt.map(frontmatter::parse_lines).unwrap_or_default();

    let description = fm_map
        .get("description")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| warn("missing or empty description"))?;

    if let Some(declared) = fm_map.get("name")
        && declared != stem
    {
        return Err(warn("frontmatter name does not match folder name"));
    }

    let arguments = fm_map
        .get("arguments")
        .map(|s| frontmatter::parse_arguments(s))
        .unwrap_or_default();

    let mut seen = std::collections::HashSet::new();
    for arg in &arguments {
        if !seen.insert(arg.clone()) {
            return Err(warn("duplicate argument name in frontmatter"));
        }
    }

    let argument_hint = fm_map.get("argument-hint").cloned();
    let paths = fm_map
        .get("paths")
        .map(|s| frontmatter::parse_arguments(s))
        .unwrap_or_default();

    Ok(Skill {
        name: stem.to_string(),
        description,
        arguments,
        argument_hint,
        body: body.to_string(),
        scope_level: SCOPE_REPO,
        source_path: path.to_path_buf(),
        paths,
    })
}

/// Auto-attach cap for path-lazy skills (explicit `$name` does not count).
pub const PATH_LAZY_SKILL_CAP: usize = 2;

/// Union explicit `$skill` resolutions with up to [`PATH_LAZY_SKILL_CAP`]
/// path-matched catalog skills. Catalog order is name-sorted; already-resolved
/// names are not duplicated.
pub fn union_path_lazy_skills(
    catalog: &SkillCatalog,
    candidate_paths: &[String],
    explicit: Vec<ResolvedSkill>,
) -> Vec<ResolvedSkill> {
    let mut out = explicit;
    let mut seen: std::collections::HashSet<String> = out.iter().map(|s| s.name.clone()).collect();
    if candidate_paths.is_empty() {
        return out;
    }
    let mut auto = 0usize;
    for skill in catalog.all_skills() {
        if auto >= PATH_LAZY_SKILL_CAP {
            break;
        }
        if skill.paths.is_empty() || seen.contains(&skill.name) {
            continue;
        }
        let hits = skill.paths.iter().any(|pat| {
            candidate_paths
                .iter()
                .any(|p| crate::path_pattern::matches(pat, p))
        });
        if !hits {
            continue;
        }
        seen.insert(skill.name.clone());
        out.push(skill.for_turn(&[], ""));
        auto += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_skill_md() -> &'static str {
        "---\n\
         description: Migrate a UI component between frameworks\n\
         arguments: [from, to]\n\
         argument-hint: <from> <to>\n\
         ---\n\
         Migrate the component from $from to $to.\n"
    }

    #[test]
    fn parse_skill_loads_frontmatter_and_body() {
        let path = Path::new("migrate-component/SKILL.md");
        let skill = parse_skill(path, sample_skill_md()).unwrap();
        assert_eq!(skill.name, "migrate-component");
        assert_eq!(skill.arguments, vec!["from", "to"]);
        assert!(skill.body.contains("Migrate the component"));
    }

    #[test]
    fn parse_skill_accepts_capitalized_frontmatter_keys() {
        let path = Path::new("full-plan/SKILL.md");
        let src = "---\nName: full-plan\nDescription: Execute all phases of a plan\n---\nBody\n";
        let skill = parse_skill(path, src).unwrap();
        assert_eq!(skill.name, "full-plan");
        assert_eq!(skill.description, "Execute all phases of a plan");
    }

    #[test]
    fn parse_skill_rejects_missing_description() {
        let path = Path::new("bad/SKILL.md");
        let src = "---\nname: bad\n---\nbody\n";
        let err = parse_skill(path, src).unwrap_err();
        assert!(err.message.contains("description"));
    }

    #[test]
    fn render_delegates_to_substitute() {
        let path = Path::new("migrate-component/SKILL.md");
        let skill = parse_skill(path, sample_skill_md()).unwrap();
        let args = vec!["React".into(), "Vue".into()];
        let rendered = skill.render(&args, "React Vue");
        assert!(rendered.contains("React"));
        assert!(rendered.contains("Vue"));
    }

    #[test]
    fn for_turn_names_the_folder_only_when_it_ships_more_than_skill_md() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join("SKILL.md"), sample_skill_md()).unwrap();
        let skill = parse_skill(&bare.join("SKILL.md"), sample_skill_md()).unwrap();
        assert_eq!(skill.for_turn(&[], "").folder, None);

        std::fs::create_dir_all(bare.join("references")).unwrap();
        let turn = skill.for_turn(&["React".into(), "Vue".into()], "React Vue");
        assert_eq!(turn.folder, Some(bare));
        assert_eq!(turn.rendered_body, skill.render(&["React".into(), "Vue".into()], "React Vue"));
    }

    #[test]
    fn parse_skill_reads_paths_frontmatter() {
        let path = Path::new("memory-notes/SKILL.md");
        let src = "---\n\
                   description: Memory module notes\n\
                   paths: [crates/gaviero-core/src/memory/**]\n\
                   ---\n\
                   Remember the writer task.\n";
        let skill = parse_skill(path, src).unwrap();
        assert_eq!(
            skill.paths,
            vec!["crates/gaviero-core/src/memory/**".to_string()]
        );
    }

    /// jabrena/plinth `skills/304-frameworks-spring-boot-security/SKILL.md`
    /// (frontmatter verbatim): digit-led name, long one-line description
    /// with colons and dashes, `license`, nested `metadata`.
    #[test]
    fn plinth_spring_security_skill_parses() {
        let path = Path::new("skills/304-frameworks-spring-boot-security/SKILL.md");
        let src = "---\n\
name: 304-frameworks-spring-boot-security\n\
description: Use when you need to design, review, or improve security in Spring Boot applications \u{2014} including SecurityFilterChain, OAuth2/JWT resource server patterns, form login basics, method security (@PreAuthorize), CSRF and CORS for APIs. This should trigger for requests such as Add Spring Boot security support; Review Spring Boot security configuration. Part of Plinth Toolkit\n\
license: Apache-2.0\n\
metadata:\n  author: Juan Antonio Bre\u{f1}a Moral\n  version: 0.19.0\n\
---\n# Spring Boot Security Guidelines\n";
        let skill = parse_skill(path, src).unwrap();
        assert_eq!(skill.name, "304-frameworks-spring-boot-security");
        assert!(skill.description.starts_with("Use when you need to design"));
        assert!(skill.body.starts_with("# Spring Boot Security Guidelines"));
    }

    fn write_skill(root: &Path, name: &str, paths: &str, body: &str) {
        let dir = root.join(".gaviero").join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\ndescription: {name} skill\npaths: {paths}\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn path_lazy_matches_memory_glob_not_tui_and_caps_at_two() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(
            tmp.path(),
            "memory-notes",
            "crates/gaviero-core/src/memory/**",
            "memory notes body",
        );
        write_skill(
            tmp.path(),
            "alpha-mem",
            "crates/gaviero-core/src/memory/**",
            "alpha body",
        );
        write_skill(
            tmp.path(),
            "beta-mem",
            "crates/gaviero-core/src/memory/**",
            "beta body",
        );
        write_skill(tmp.path(), "other", "crates/gaviero-tui/**", "other body");
        let ws = crate::workspace::Workspace::single_folder(tmp.path().to_path_buf());
        let (catalog, _) = SkillCatalog::scan(&ws, Path::new("/nonexistent"));

        let hit = union_path_lazy_skills(
            &catalog,
            &["crates/gaviero-core/src/memory/writer.rs".into()],
            Vec::new(),
        );
        assert!(
            hit.iter().any(|s| s.name == "alpha-mem"),
            "memory glob should attach for writer.rs; got {:?}",
            hit.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()
        );
        assert_eq!(hit.len(), PATH_LAZY_SKILL_CAP);
        assert!(
            !hit.iter().any(|s| s.name == "memory-notes"),
            "third matching skill is dropped by the cap of 2"
        );

        let miss = union_path_lazy_skills(
            &catalog,
            &["crates/gaviero-tui/src/app.rs".into()],
            Vec::new(),
        );
        assert!(
            miss.iter().all(|s| s.name != "memory-notes"),
            "memory glob must not attach for TUI app.rs"
        );
        assert!(miss.iter().any(|s| s.name == "other"));

        let explicit = vec![ResolvedSkill {
            name: "other".into(),
            scope_level: SCOPE_REPO,
            rendered_body: "explicit other".into(),
            folder: None,
        }];
        let mixed = union_path_lazy_skills(
            &catalog,
            &["crates/gaviero-core/src/memory/writer.rs".into()],
            explicit,
        );
        assert!(mixed.iter().any(|s| s.name == "other"));
        assert!(mixed.iter().any(|s| s.name != "other"));
        assert_eq!(
            mixed.iter().filter(|s| s.name == "other").count(),
            1,
            "explicit $other must not be duplicated"
        );
        // explicit does not count against the cap of 2 auto skills
        let auto = mixed.iter().filter(|s| s.name != "other").count();
        assert_eq!(auto, PATH_LAZY_SKILL_CAP);
    }
}
