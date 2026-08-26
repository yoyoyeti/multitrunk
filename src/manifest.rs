use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ancestry;

const FILE: &str = ".mt.toml";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RepoSource {
    #[default]
    New,
    Attach,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub task: String,
    pub repos: Vec<RepoEntry>,
}

#[derive(Debug, PartialEq)]
pub struct RepoEntry {
    pub name: String,
    pub ancestry: Vec<String>,
    pub branch: Option<String>,
    pub source: RepoSource,
    pub pushed: bool,
}

#[derive(Deserialize)]
struct RepoEntryDe {
    name: String,
    ancestry: Option<Vec<String>>,
    base: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    source: RepoSource,
    #[serde(default)]
    pushed: bool,
}

impl Serialize for RepoEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct RepoEntrySer<'a> {
            name: &'a str,
            ancestry: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            branch: &'a Option<String>,
            #[serde(skip_serializing_if = "is_default_source")]
            source: &'a RepoSource,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            pushed: bool,
        }
        RepoEntrySer {
            name: &self.name,
            ancestry: &self.ancestry,
            branch: &self.branch,
            source: &self.source,
            pushed: self.pushed,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RepoEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let de = RepoEntryDe::deserialize(deserializer)?;
        let ancestry = match de.ancestry {
            Some(ancestry) if !ancestry.is_empty() => ancestry,
            _ => match de.base {
                Some(base) => ancestry::migrate_legacy_base(&base, None),
                None => {
                    return Err(serde::de::Error::custom(
                        "repo entry requires non-empty ancestry or legacy base",
                    ));
                }
            },
        };
        Ok(RepoEntry {
            name: de.name,
            ancestry,
            branch: de.branch,
            source: de.source,
            pushed: de.pushed,
        })
    }
}

fn is_default_source(s: &RepoSource) -> bool {
    *s == RepoSource::New
}

impl RepoSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            RepoSource::New => "new",
            RepoSource::Attach => "attach",
        }
    }
}

impl RepoEntry {
    pub fn nearest(&self) -> &str {
        ancestry::nearest(&self.ancestry).expect("repo ancestry must not be empty")
    }

    pub fn branch_name<'a>(&'a self, task: &'a str) -> &'a str {
        self.branch.as_deref().unwrap_or(task)
    }
}

impl Manifest {
    /// `repos` pairs each repo name with its ancestry chain (nearest last).
    pub fn new(task: &str, repos: Vec<(String, Vec<String>)>) -> Manifest {
        Manifest {
            task: task.to_string(),
            repos: repos
                .into_iter()
                .map(|(name, ancestry)| RepoEntry {
                    name,
                    ancestry,
                    branch: None,
                    source: RepoSource::New,
                    pushed: false,
                })
                .collect(),
        }
    }

    pub fn load(task_dir: &Path) -> Result<Manifest> {
        let path = task_dir.join(FILE);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, task_dir: &Path) -> Result<()> {
        let path = task_dir.join(FILE);
        let text = toml::to_string_pretty(self).context("serializing manifest")?;
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
    }

    pub fn repo(&self, name: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| r.name == name)
    }

    pub fn mark_pushed(&mut self, repo: &str) {
        if let Some(r) = self.repos.iter_mut().find(|r| r.name == repo) {
            r.pushed = true;
        }
    }

    /// Prepend each repo's default branch when missing from ancestry.
    pub fn heal_ancestries(
        &mut self,
        mut default_for: impl FnMut(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<bool> {
        let mut changed = false;
        for entry in &mut self.repos {
            let Ok(default) = default_for(&entry.name) else {
                continue;
            };
            if ancestry::heal_ancestry(&mut entry.ancestry, &default) {
                changed = true;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_legacy_base_as_single_ancestry() {
        let m: Manifest = toml::from_str(
            r#"
task = "t"
[[repos]]
name = "api"
base = "web-integration-tests"
"#,
        )
        .unwrap();
        assert_eq!(
            m.repo("api").unwrap().ancestry,
            vec!["web-integration-tests"]
        );
        assert_eq!(m.repo("api").unwrap().nearest(), "web-integration-tests");
    }

    #[test]
    fn writes_ancestry_not_base() {
        let dir = tempfile::tempdir().unwrap();
        let m = Manifest::new(
            "t",
            vec![("api".into(), vec!["main".into(), "p".into()])],
        );
        m.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(".mt.toml")).unwrap();
        assert!(text.contains("ancestry"));
        assert!(!text.contains("base"));
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let m = Manifest::new(
            "migrate-foo",
            vec![
                ("api".into(), vec!["main".into()]),
                ("web".into(), vec!["master".into()]),
            ],
        );
        m.save(dir.path()).unwrap();
        let loaded = Manifest::load(dir.path()).unwrap();
        assert_eq!(m, loaded);
        assert_eq!(loaded.repo("web").unwrap().nearest(), "master");
    }

    #[test]
    fn marks_state() {
        let mut m = Manifest::new("t", vec![("api".into(), vec!["main".into()])]);
        assert!(!m.repo("api").unwrap().pushed);
        m.mark_pushed("api");
        assert!(m.repo("api").unwrap().pushed);
    }

    #[test]
    fn omitted_branch_and_source_default_for_old_manifests() {
        let text = r#"
task = "t"
[[repos]]
name = "api"
base = "main"
"#;
        let m: Manifest = toml::from_str(text).unwrap();
        assert_eq!(m.repo("api").unwrap().branch_name("t"), "t");
        assert_eq!(m.repo("api").unwrap().source, RepoSource::New);
    }

    #[test]
    fn stores_explicit_branch_and_attach_source() {
        let dir = tempfile::tempdir().unwrap();
        let m = Manifest {
            task: "fax-out".into(),
            repos: vec![RepoEntry {
                name: "api".into(),
                ancestry: vec!["main".into()],
                branch: Some("FEAT-7-fax-outgoing".into()),
                source: RepoSource::Attach,
                pushed: false,
            }],
        };
        m.save(dir.path()).unwrap();
        let loaded = Manifest::load(dir.path()).unwrap();
        assert_eq!(
            loaded.repo("api").unwrap().branch_name("fax-out"),
            "FEAT-7-fax-outgoing"
        );
        assert_eq!(loaded.repo("api").unwrap().source, RepoSource::Attach);
    }
}
