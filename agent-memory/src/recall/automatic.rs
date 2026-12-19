//! Receiver-owned automatic recall policy. Manual operations use the complete
//! configuration. Only a per-request projection is passed to automatic readers.

use super::brief::project_key;
use super::config::{
    normalize_for_compare, validate_drive_path, RecallConfig, SourceConfig, SourceKind,
    CONFIG_VERSION_V3,
};
use super::recent::RECENT_SOURCE_KINDS;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AutomaticRecall(BTreeMap<String, Scope>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Local,
    LocalProject(String),
    Mapped(Vec<Project>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Project {
    remote: String,
    local: String,
}

fn matches_path(actual: &str, expected: &str) -> bool {
    validate_drive_path(actual, "").is_ok()
        && !actual.chars().any(char::is_control)
        && normalize_for_compare(actual) == normalize_for_compare(expected)
}

/// A foreign project is never passed to Path, canonicalize or git discovery.
/// Slash is the only separator on POSIX, even on a Windows receiver.
fn lexical_project(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    if raw.starts_with('/') && !raw.starts_with("//") {
        let parts: Vec<_> = raw.split('/').filter(|part| !part.is_empty()).collect();
        if parts.is_empty() || parts.iter().any(|p| matches!(*p, "." | "..")) {
            return None;
        }
        return Some(format!("/{}", parts.join("/")));
    }
    validate_drive_path(raw, "").ok()?;
    if raw[2..]
        .split(['/', '\\'])
        .any(|part| part.ends_with(['.', ' ']) || part.contains(':'))
    {
        return None;
    }
    let key = normalize_for_compare(raw);
    (key.len() > 3).then_some(key)
}

fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| root.ends_with('/') || tail.starts_with('/'))
}

/// The binding must match its declaration exactly, but declarations
/// spelling out a default and declarations omitting it name the same
/// carrier. Two approvals must never authorize that carrier twice.
#[derive(Default)]
struct Carriers {
    databases: BTreeSet<String>,
    rollouts: Vec<String>,
    roots: BTreeSet<(String, String)>,
}

impl Carriers {
    fn insert(&mut self, source: &SourceConfig) -> bool {
        let root = normalize_for_compare(&source.root);
        let effective = |explicit: Option<&str>, name: &str| {
            explicit
                .map(normalize_for_compare)
                .unwrap_or_else(|| normalize_for_compare(&format!("{root}/{name}")))
        };
        match source.kind {
            SourceKind::Opencode => self
                .databases
                .insert(effective(source.db.as_deref(), "opencode.db")),
            SourceKind::Hermes => source
                .db
                .as_deref()
                .is_some_and(|db| self.databases.insert(normalize_for_compare(db))),
            SourceKind::Codex => {
                let storage = effective(source.storage.as_deref(), "sessions");
                if self
                    .rollouts
                    .iter()
                    .any(|other| within(&storage, other) || within(other, &storage))
                {
                    return false;
                }
                self.rollouts.push(storage);
                self.databases.insert(effective(
                    source.db.as_deref(),
                    crate::codex_state_db::CODEX_STATE_DB_FILENAME,
                ))
            }
            _ => self.roots.insert((source.kind.as_str().to_string(), root)),
        }
    }
}

impl AutomaticRecall {
    pub(crate) fn parse(value: &Value, sources: &[SourceConfig]) -> Option<Self> {
        let object = value.as_object()?;
        let entries = object.get("sources")?.as_array()?;
        if object.len() != 1 || entries.is_empty() {
            return None;
        }
        let mut bindings = BTreeMap::new();
        let mut carriers = Carriers::default();
        for entry in entries {
            let fields = entry.as_object()?;
            if fields.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "source_id" | "kind" | "root" | "db" | "storage" | "scope" | "projects"
                )
            }) {
                return None;
            }
            let id = entry.get("source_id")?.as_str()?;
            let source = sources.iter().find(|s| s.source_id == id && s.enabled)?;
            if !RECENT_SOURCE_KINDS.contains(&source.kind.as_str())
                || entry.get("kind")?.as_str()? != source.kind.as_str()
                || !matches_path(entry.get("root")?.as_str()?, &source.root)
            {
                return None;
            }
            for (key, expected) in [("db", &source.db), ("storage", &source.storage)] {
                match (fields.get(key), expected) {
                    (None, None) => (),
                    (Some(Value::String(path)), Some(expected)) if matches_path(path, expected) => {
                        ()
                    }
                    _ => return None,
                }
            }
            if !carriers.insert(source) {
                return None;
            }
            let scope = match entry.get("scope")?.as_str()? {
                "local" if !fields.contains_key("projects") => Scope::Local,
                "mapped" => {
                    let mut projects: Vec<Project> = Vec::new();
                    for mapping in entry.get("projects")?.as_array()? {
                        let remote = lexical_project(mapping.get("remote_root")?.as_str()?)?;
                        let local = mapping.get("local_root")?.as_str()?;
                        lexical_project(local)?;
                        if mapping.as_object()?.len() != 2
                            || projects
                                .iter()
                                .any(|p| within(&remote, &p.remote) || within(&p.remote, &remote))
                        {
                            return None;
                        }
                        projects.push(Project {
                            remote,
                            local: local.to_string(),
                        });
                    }
                    if projects.is_empty() {
                        return None;
                    }
                    Scope::Mapped(projects)
                }
                _ => return None,
            };
            if bindings.insert(id.to_string(), scope).is_some() {
                return None;
            }
        }
        Some(Self(bindings))
    }

    pub(crate) fn local_pointer(&self, source: &str) -> bool {
        matches!(self.0.get(source), Some(Scope::LocalProject(_)))
    }

    pub(crate) fn project_scoped(&self, source: &str) -> bool {
        matches!(
            self.0.get(source),
            Some(Scope::Mapped(_) | Scope::LocalProject(_))
        )
    }

    pub(crate) fn unique_keys(text: &str) -> bool {
        serde_json::from_str::<UniqueKeys>(text).is_ok()
    }

    /// Apply only to the projection returned by automatic_config. A mapped
    /// session must have a usable cwd. Replace that foreign cwd before any
    /// caller can resolve a local project key or build a display label.
    pub(crate) fn authorize(&self, source: &str, cwd: &mut Option<String>) -> bool {
        match self.0.get(source) {
            Some(Scope::Local) => true,
            Some(Scope::LocalProject(current)) => {
                cwd.as_deref()
                    .and_then(|raw| local_project(Path::new(raw)))
                    .as_ref()
                    == Some(current)
            }
            Some(Scope::Mapped(projects)) => {
                let Some(remote) = cwd.as_deref().and_then(lexical_project) else {
                    return false;
                };
                let Some(project) = projects.iter().find(|p| within(&remote, &p.remote)) else {
                    return false;
                };
                *cwd = Some(project.local.clone());
                true
            }
            None => false,
        }
    }

    // Only an unambiguous project mismatch can exempt a new carrier
    // from the evidence freshness veto. Unknown paths still veto.
    pub(super) fn outside_project(&self, source: &str, cwd: &str) -> bool {
        match self.0.get(source) {
            Some(Scope::Mapped(projects)) => lexical_project(cwd).is_some_and(|path| {
                !projects.is_empty() && projects.iter().all(|p| !within(&path, &p.remote))
            }),
            Some(Scope::LocalProject(current)) => {
                local_project(Path::new(cwd)).is_some_and(|path| &path != current)
            }
            _ => false,
        }
    }
}

fn local_project(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let path = if let Some(drive) = raw.strip_prefix(r"\\?\") {
        validate_drive_path(drive, "").ok()?;
        Path::new(drive)
    } else {
        path
    };
    lexical_project(path.to_str()?)?;
    lexical_project(&project_key(path))
}

impl RecallConfig {
    /// Remove unbound providers before constructing any search or recent
    /// requests. A missing/malformed policy is an empty projection in v3.
    pub(crate) fn automatic_config(&self, cwd: Option<&Path>) -> Option<Self> {
        self.automatic_projection(cwd, false)
    }

    /// Evidence always requires an explicit receiver policy and a local project.
    pub(crate) fn evidence_config(&self, cwd: &Path) -> Option<Self> {
        if self.version != CONFIG_VERSION_V3 || !cwd.is_dir() {
            return None;
        }
        local_project(cwd)?;
        self.automatic_projection(Some(cwd), true)
    }

    pub(crate) fn pointer_config(&self, cwd: Option<&Path>, host: Option<&str>) -> Option<Self> {
        self.automatic_projection(cwd, host == Some("dsh"))
    }

    /// Retain the exact request's mapped approvals and Codex policy.
    /// Local hits may need to compete before the final project check.
    pub(crate) fn pointer_competitors(&self) -> Self {
        let mut live = self.clone();
        for source in &live.sources {
            if source.kind != SourceKind::Codex {
                if let Some(scope @ Scope::LocalProject(_)) =
                    live.automatic_recall.0.get_mut(&source.source_id)
                {
                    *scope = Scope::Local;
                }
            }
        }
        live
    }

    fn automatic_projection(&self, cwd: Option<&Path>, project_only: bool) -> Option<Self> {
        let mut config = self.clone();
        if self.version < CONFIG_VERSION_V3 {
            return Some(config);
        }
        let mapped_current = cwd.and_then(|path| {
            lexical_project(path.to_str()?)?;
            lexical_project(&project_key(path))
        });
        let current = mapped_current
            .clone()
            .or_else(|| cwd.and_then(local_project));
        if project_only {
            let key = current.as_ref()?;
            for scope in config.automatic_recall.0.values_mut() {
                if matches!(scope, Scope::Local) {
                    *scope = Scope::LocalProject(key.clone());
                }
            }
        }
        let bindings = &mut config.automatic_recall.0;
        bindings.retain(|_, scope| match scope {
            Scope::Local => true,
            Scope::LocalProject(key) => current.as_ref() == Some(key),
            Scope::Mapped(projects) => {
                projects.retain(|p| {
                    mapped_current.is_some() && lexical_project(&p.local) == mapped_current
                });
                !projects.is_empty()
            }
        });
        config
            .sources
            .retain(|s| bindings.contains_key(&s.source_id));
        config.source_order.retain(|id| bindings.contains_key(id));
        (!config.sources.is_empty()).then_some(config)
    }
}

// serde_json::Value deliberately collapses duplicate members. This second
// pass over the same bytes only validates key uniqueness, including escaped
// spellings. A failure disables automatic recall without blocking manual use.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unambiguous JSON")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom("duplicate member"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
}

#[cfg(test)]
pub(super) fn fixture_file(dir: &std::path::Path, name: &str, body: &str) {
    use std::io::Write;
    let mut temp = tempfile::NamedTempFile::new_in(dir).unwrap();
    temp.write_all(body.as_bytes()).unwrap();
    temp.persist(dir.join(name)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        json!({
            "version": 3,
            "domain": "default",
            "interpreter": {"kb": {"command": "C:/tools/python.exe"}},
            "sources": [
                {"source_id":"local", "kind":"codex", "root":"C:/fixture", "db":"C:/fixture/db", "storage":"C:/fixture/data", "enabled":true},
                {"source_id":"other", "kind":"dsh", "root":"D:/fixture", "enabled":true}
            ],
            "source_order":["other", "local"],
            "automatic_recall":{"sources":[
                {"source_id":"local", "kind":"codex", "root":"c:\\fixture\\", "db":"c:/fixture/DB", "storage":"C:/fixture//data", "scope":"local"}
            ]}
        })
    }

    #[test]
    fn pointer_project_is_request_local_and_resolves_registered_worktrees() {
        let config = RecallConfig::from_value(&fixture()).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("one/repo");
        let second = tmp.path().join("two/repo");
        let tree = tmp.path().join("tree");
        let registration = main.join(".git/worktrees/test");
        for dir in [&registration, &tree, &second] {
            std::fs::create_dir_all(dir).unwrap();
        }
        fixture_file(&main.join(".git"), "HEAD", "ref: refs/heads/main\n");
        fixture_file(
            &tree,
            ".git",
            &format!("gitdir: {}\n", registration.display()),
        );
        fixture_file(
            &registration,
            "gitdir",
            &format!("{}\n", tree.join(".git").display()),
        );
        let dsh = Some("dsh");
        assert!(config.pointer_config(None, dsh).is_none());
        assert!(config
            .pointer_config(Some(Path::new("repo")), dsh)
            .is_none());
        let view = config.pointer_config(Some(&tree), dsh).unwrap();
        let allows = |path: &Path| {
            view.automatic_recall
                .authorize("local", &mut Some(path.display().to_string()))
        };
        assert!(allows(&main.join("src")));
        assert!(allows(&tree));
        #[cfg(windows)]
        {
            // Exercise the drive prefix lexically, without resolving the fixture.
            let drive = main.to_str().unwrap().replace('/', r"\");
            let drive = drive.strip_prefix(r"\\?\").unwrap_or(&drive);
            let prefixed = std::path::PathBuf::from(format!(r"\\?\{drive}"));
            assert!(allows(&prefixed));
            assert!(config.pointer_config(Some(&prefixed), dsh).is_some());
            assert!(!allows(Path::new(r"\\?\UNC\server\share")));
        }
        assert!(!allows(&second));
        assert!(!allows(Path::new("repo")));
        assert!(!view.automatic_recall.authorize("local", &mut None));
        for host in [None, Some("codex")] {
            assert!(config
                .pointer_config(None, host)
                .unwrap()
                .automatic_recall
                .authorize("local", &mut None));
        }
        assert!(config
            .automatic_config(None)
            .unwrap()
            .automatic_recall
            .authorize("local", &mut None));
    }

    fn closed(value: &Value) {
        let config = RecallConfig::from_value(value).unwrap();
        assert_eq!(config.enabled_sources(), ["local", "other"]);
        assert!(config.automatic_config(None).is_none());
    }

    #[test]
    fn exact_source_identity_and_version_gate() {
        let raw = fixture();
        let config = RecallConfig::from_value(&raw).unwrap();
        let filtered = config.automatic_config(None).unwrap();
        assert_eq!(filtered.enabled_sources(), ["local"]);
        assert_eq!(filtered.source_order, ["local"]);
        for (key, value) in [
            ("source_id", json!("LOCAL")),
            ("kind", json!("dsh")),
            ("root", json!("C:/fixtures")),
            ("db", json!("C:/fixture/db2")),
            ("storage", json!("C:/fixture/data2")),
            ("scope", json!("LOCAL")),
            ("scope", json!("mapped")),
            ("projects", json!([])),
            ("extra", json!(true)),
            ("storage", Value::Null),
        ] {
            let mut changed = raw.clone();
            changed["automatic_recall"]["sources"][0][key] = value;
            closed(&changed);
        }
        for key in ["source_id", "kind", "root", "scope", "db", "storage"] {
            let mut missing = raw.clone();
            missing["automatic_recall"]["sources"][0]
                .as_object_mut()
                .unwrap()
                .remove(key);
            closed(&missing);
        }
        let mut v2 = raw.clone();
        v2["version"] = json!(2);
        assert!(RecallConfig::from_value(&v2).is_err());
        v2.as_object_mut().unwrap().remove("automatic_recall");
        let legacy = RecallConfig::from_value(&v2).unwrap();
        assert_eq!(legacy.automatic_config(None).unwrap(), legacy);
        v2["version"] = json!(3);
        closed(&v2);
        for bad in [json!({"sources":[]}), Value::Null, json!(false), json!({})] {
            v2["automatic_recall"] = bad;
            closed(&v2);
        }
    }

    #[test]
    fn duplicate_carriers_include_defaults_overlapping_storage_and_shared_databases() {
        for (first, second, approved) in [
            (
                json!({"kind":"codex"}),
                json!({"kind":"codex","db":"C:/fixture/state_5.sqlite","storage":"C:/fixture/sessions"}),
                false,
            ),
            (
                json!({"kind":"codex"}),
                json!({"kind":"codex","db":"C:/fixture/other","storage":"C:/fixture/sessions/sub"}),
                false,
            ),
            (
                json!({"kind":"codex"}),
                json!({"kind":"codex","db":"C:/fixture/other","storage":"C:/fixture/sessions2"}),
                true,
            ),
            (
                json!({"kind":"opencode"}),
                json!({"kind":"opencode","storage":"C:/fixture/project2","db":"C:/fixture/opencode.db"}),
                false,
            ),
            (
                json!({"kind":"hermes","db":"C:/fixture/opencode.db"}),
                json!({"kind":"opencode"}),
                false,
            ),
            (json!({"kind":"hermes"}), json!({"kind":"opencode"}), false),
            (json!({"kind":"dsh"}), json!({"kind":"dsh"}), false),
        ] {
            let mut raw = fixture();
            raw["automatic_recall"]["sources"] = json!([{}, {}]);
            for (index, (id, mut fields)) in [("local", first), ("other", second)]
                .into_iter()
                .enumerate()
            {
                fields["source_id"] = json!(id);
                fields["root"] = json!("C:/fixture");
                fields["enabled"] = json!(true);
                raw["sources"][index] = fields.clone();
                fields.as_object_mut().unwrap().remove("enabled");
                fields["scope"] = json!("local");
                raw["automatic_recall"]["sources"][index] = fields;
            }
            let config = RecallConfig::from_value(&raw).unwrap();
            assert_eq!(config.automatic_config(None).is_some(), approved, "{raw}");
        }
    }

    #[test]
    fn duplicate_version_cannot_downgrade_automatic_recall() {
        let mut raw = fixture();
        raw.as_object_mut().unwrap().remove("automatic_recall");
        let temp = tempfile::tempdir().unwrap();
        for (i, version) in [
            r#""version":3,"version":2"#,
            r#""version":3,"v\u0065rsion":2"#,
            r#""version":2,"version":3"#,
        ]
        .iter()
        .enumerate()
        {
            let text = raw.to_string().replace(r#""version":3"#, version);
            let name = format!("config-{i}.json");
            fixture_file(temp.path(), &name, &text);
            let result = crate::recall::load_config(&temp.path().join(name));
            if i < 2 {
                assert!(result.is_err());
            } else {
                let config = result.unwrap();
                assert_eq!(config.enabled_sources().len(), 2);
                assert!(config.automatic_config(None).is_none());
            }
        }
        let mut alias = fixture();
        alias["Automatic-Recall"] = json!({});
        closed(&alias);
    }

    #[test]
    fn ambiguous_bindings_fail_closed_including_json_duplicates() {
        let mut raw = fixture();
        let entry = raw["automatic_recall"]["sources"][0].clone();
        raw["automatic_recall"]["sources"] = json!([entry, entry]);
        closed(&raw);
        raw["automatic_recall"]["sources"][1]["source_id"] = json!("other");
        raw["sources"][1] = raw["sources"][0].clone();
        raw["sources"][1]["source_id"] = json!("other");
        closed(&raw);
        let file = tempfile::NamedTempFile::new().unwrap();
        let text = fixture().to_string().replace(
            r#""scope":"local""#,
            r#""sc\u006fpe":"mapped","scope":"local""#,
        );
        use std::io::Write;
        file.as_file().write_all(text.as_bytes()).unwrap();
        let config = crate::recall::load_config(file.path()).unwrap();
        assert_eq!(config.enabled_sources().len(), 2);
        assert!(config.automatic_config(None).is_none());
    }

    #[test]
    fn foreign_paths_are_lexical_and_bound_to_the_requested_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("current");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        fixture_file(&root.join(".git"), "HEAD", "ref: refs/heads/main\n");
        let mut raw = fixture();
        raw["automatic_recall"]["sources"][0]["scope"] = json!("mapped");
        raw["automatic_recall"]["sources"][0]["projects"] = json!([
            {"remote_root":"/srv/Proj","local_root":root},
            {"remote_root":r"E:\Dev\Src","local_root":root},
            {"remote_root":"/srv/other","local_root":temp.path().join("other")}
        ]);
        let config = RecallConfig::from_value(&raw).unwrap();
        assert!(config.automatic_config(None).is_none());
        let view = config.automatic_config(Some(&root.join("nested"))).unwrap();
        for remote in [
            "/srv/Proj",
            "/srv/Proj/a/b",
            "e:/dev/SRC",
            "E:\\dev/src\\subdir",
        ] {
            let mut cwd = Some(remote.to_string());
            assert!(view.automatic_recall.authorize("local", &mut cwd));
            assert_eq!(cwd.as_deref(), root.to_str());
        }
        for remote in [
            "/srv/other",
            "/srv/project",
            "/srv/PROJ",
            "/srv/Proj-a",
            "/srv/Proj/../a",
            "/srv/Proj\\sub",
            "e:/dev/src2",
            "E:/dev/src/.. /other",
            "E:/dev/src/../../other",
            "relative",
            "//srv/Proj",
            "",
        ] {
            let mut cwd = Some(remote.to_string());
            assert!(
                !view.automatic_recall.authorize("local", &mut cwd),
                "{remote}"
            );
        }
        for bad in [
            "/srv/Proj/nested",
            "/srv",
            "e:/DEV/src",
            "/",
            "C:/",
            "relative",
            "/srv/./other",
        ] {
            raw["automatic_recall"]["sources"][0]["projects"][2]["remote_root"] = json!(bad);
            let config = RecallConfig::from_value(&raw).unwrap();
            assert!(config.automatic_config(Some(&root)).is_none(), "{bad}");
        }
    }
}
