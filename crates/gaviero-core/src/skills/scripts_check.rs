//! Finds scripts a skill tells the agent to run that are not in its folder.
//!
//! Only paths that clearly mean the skill's own `scripts/` folder count:
//! `…/skills/<name>/scripts/…`, and a relative `scripts/…` in a skill that has
//! such a folder. Everything else (a bare file name, the project's own
//! `scripts/`, a pattern or a placeholder) is left alone: a wrong warning costs
//! more trust than a missed one.

use std::path::Path;

const SCRIPTS: &str = "scripts/";

/// The scripts `body` names that do not exist below `folder`, each once, in
/// the order they are named. Touches the disk only when there is a mention.
pub(super) fn missing_scripts(folder: &Path, name: &str, body: &str) -> Vec<String> {
    if !body.contains(SCRIPTS) {
        return Vec::new();
    }
    let has_folder = folder.join("scripts").is_dir();
    let own_prefix = format!("skills/{name}/");
    let mut missing: Vec<String> = Vec::new();
    for (at, _) in body.match_indices(SCRIPTS) {
        let before = path_before(&body[..at]);
        let relative = before.is_empty() || before == "./";
        let full = before
            .strip_suffix(own_prefix.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with(['/', '.']));
        let own = full || (relative && has_folder);
        if !own {
            continue;
        }
        let Some(script) = script_after(&body[at + SCRIPTS.len()..]) else {
            continue;
        };
        let path = format!("{SCRIPTS}{script}");
        if !missing.contains(&path) && !folder.join(&path).exists() {
            missing.push(path);
        }
    }
    missing
}

/// The part of a path that ends `text`.
fn path_before(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || "_-./~${}<>*:".contains(*c))
        .last()
        .map_or(text.len(), |(i, _)| i);
    &text[start..]
}

/// The path that begins `text`, or `None` when it is not one plain path: empty,
/// climbing out with `..`, or going on as a pattern or a placeholder
/// (`scripts/<name>.py`, `scripts/*.sh`, `scripts/$X`).
fn script_after(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || "_-./".contains(c)))
        .unwrap_or(text.len());
    if text[end..].starts_with(['<', '*', '$', '{', '[', '?', '…']) {
        return None;
    }
    // A dot that ends the sentence, or `scripts/tools/`.
    let path = text[..end].trim_end_matches(['.', '/']);
    let climbs = path.split('/').any(|part| part == "..");
    (!path.is_empty() && !climbs).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_with(scripts: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("skills/report");
        std::fs::create_dir_all(&folder).unwrap();
        for script in scripts {
            let path = folder.join("scripts").join(script);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        (tmp, folder)
    }

    #[test]
    fn missing_scripts_are_found_once_in_order() {
        let (_tmp, folder) = folder_with(&["ok.py", "lib/util.py"]);
        let body = "Run `python3 scripts/gone.py --x`, then ./scripts/ok.py and \
                    ~/.gaviero/skills/report/scripts/lost.sh. See scripts/lib/util.py, \
                    scripts/lib/ and again scripts/gone.py.";
        assert_eq!(
            missing_scripts(&folder, "report", body),
            ["scripts/gone.py", "scripts/lost.sh"]
        );
    }

    /// A path through the skill's own folder counts even when it has no
    /// `scripts/` folder at all; a relative one then means the project's.
    #[test]
    fn a_skill_without_a_scripts_folder_is_checked_by_full_path_only() {
        let (_tmp, folder) = folder_with(&[]);
        let body = "Run .gaviero/skills/report/scripts/a.py and scripts/deploy.sh";
        assert_eq!(missing_scripts(&folder, "report", body), ["scripts/a.py"]);
    }

    #[test]
    fn paths_of_other_projects_are_not_checked() {
        let (_tmp, folder) = folder_with(&["ok.py"]);
        for body in [
            "Use crates/x/scripts/deploy.sh",
            "See skills/other/scripts/gone.py",
            "See skills/my-report/scripts/gone.py",
            "Run $ROOT/scripts/gone.py",
            "Run <project>/scripts/gone.py",
            "Write scripts/<name>.py, scripts/*.sh, scripts/$X or scripts/{a,b}.py",
            "Put it in scripts/",
            "Run ok.py or gone.py",
            "Never scripts/../../x.py",
            "The folder myscripts/gone.py",
        ] {
            assert!(missing_scripts(&folder, "report", body).is_empty(), "{body}");
        }
    }

    /// Prints what the check says about a real skills folder:
    /// `SKILLS_DIR=<folder> cargo test -p gaviero-core --lib check_a_real_skills_folder -- --ignored --nocapture`
    #[test]
    #[ignore = "reads the folder named in SKILLS_DIR"]
    fn check_a_real_skills_folder() {
        let dir = std::env::var("SKILLS_DIR").expect("SKILLS_DIR");
        let (mut skills, mut mentions) = (0, 0);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let folder = entry.path();
            let Ok(body) = std::fs::read_to_string(folder.join("SKILL.md")) else {
                continue;
            };
            skills += 1;
            mentions += body.matches(SCRIPTS).count();
            let name = entry.file_name().to_string_lossy().into_owned();
            for path in missing_scripts(&folder, &name, &body) {
                println!("{name}: {path} is missing");
            }
        }
        println!("{skills} skills, {mentions} mentions of {SCRIPTS}");
    }
}
