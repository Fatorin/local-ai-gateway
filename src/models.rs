//! Which language models exist and how to start them. The `[llama]` part of config.toml and the
//! model folder are read again on every use, so neither needs a restart.

use crate::config::{Config, Llama};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

pub struct Models {
    config: PathBuf,
    current: Mutex<Current>,
}

struct Current {
    text: String,
    llama: Arc<Llama>,
    /// Why the newest version of the file is not in use.
    error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub name: String,
    pub path: PathBuf,
    pub mmproj: Option<PathBuf>,
    pub args: Vec<String>,
    pub size: u64,
}

pub struct Snapshot {
    pub llama: Arc<Llama>,
    pub models: Vec<Model>,
    /// Things the user should know, such as a mistake in the config.
    pub problems: Vec<String>,
}

/// Everything that decides how llama-server is started. A difference means it must restart.
#[derive(Clone)]
pub struct Launch {
    pub model: String,
    pub exe: PathBuf,
    pub port: u16,
    pub args: Vec<OsString>,
    pub start_timeout_secs: u64,
}

impl Snapshot {
    pub fn default_model(&self) -> Option<&Model> {
        match &self.llama.default_model {
            Some(name) => self.find(name),
            None => self.models.first(),
        }
    }

    pub fn find(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.name == name)
    }

    pub fn launch(&self, model: &Model) -> Launch {
        let mut args: Vec<OsString> = vec!["--model".into(), model.path.clone().into()];
        if let Some(mmproj) = &model.mmproj {
            args.extend(["--mmproj".into(), mmproj.clone().into()]);
        }
        let port = self.llama.port.to_string();
        let ours = ["--host", "127.0.0.1", "--port", &port, "--no-ui", "--alias"];
        args.extend(ours.map(OsString::from));
        args.push(model.name.clone().into());
        // Later arguments win, so a model can override the shared ones.
        args.extend(
            self.llama
                .args
                .iter()
                .chain(&model.args)
                .map(OsString::from),
        );
        Launch {
            model: model.name.clone(),
            exe: self.llama.exe.clone(),
            port: self.llama.port,
            args,
            start_timeout_secs: self.llama.start_timeout_secs,
        }
    }
}

impl Models {
    pub fn new(config: PathBuf, llama: Llama) -> Self {
        let current = Current {
            text: String::new(),
            llama: Arc::new(llama),
            error: None,
        };
        Self {
            config,
            current: Mutex::new(current),
        }
    }

    /// The `[llama]` settings; the last good ones while the file has a mistake in it.
    pub fn settings(&self) -> (Arc<Llama>, Option<String>) {
        let mut current = self.current.lock().unwrap();
        match std::fs::read_to_string(&self.config) {
            Ok(text) if text != current.text || current.error.is_some() => {
                let base = self.config.parent().unwrap_or(Path::new("."));
                match Config::parse(&text, base) {
                    Ok(config) => {
                        current.llama = Arc::new(config.llama);
                        current.error = None;
                    }
                    Err(e) => {
                        if text != current.text {
                            tracing::warn!("config.toml not applied: {e:#}");
                        }
                        current.error = Some(format!("config.toml: {e:#}"));
                    }
                }
                current.text = text;
            }
            Ok(_) => {}
            Err(e) => current.error = Some(format!("cannot read config.toml: {e}")),
        }
        (current.llama.clone(), current.error.clone())
    }

    pub fn snapshot(&self) -> Snapshot {
        let (llama, error) = self.settings();
        let mut problems: Vec<String> = error.into_iter().collect();
        let models = list(&llama, &mut problems);
        if let Some(name) = &llama.default_model
            && !models.iter().any(|model| model.name == *name)
        {
            problems.push(format!("default_model {name:?} does not exist"));
        }
        Snapshot {
            llama,
            models,
            problems,
        }
    }

    pub fn set_default(&self, name: &str) -> Result<()> {
        self.edit(|document| {
            document["llama"]["default_model"] = value(name);
            Ok(())
        })
    }

    pub fn set_args(&self, name: &str, args: &[String]) -> Result<()> {
        // These are how the gateway finds and reaches the server.
        const OURS: [&str; 9] = [
            "--model",
            "-m",
            "--host",
            "--port",
            "--api-key",
            "--api-key-file",
            "--alias",
            "-a",
            "--models-dir",
        ];
        if let Some(arg) = args.iter().find(|arg| OURS.contains(&arg.as_str())) {
            bail!("{arg} is set by the gateway");
        }
        self.edit(|document| set_model_args(document, name, args))
    }

    /// Changes config.toml, keeping its comments and layout.
    fn edit(&self, change: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
        let _one_at_a_time = self.current.lock().unwrap();
        let text = std::fs::read_to_string(&self.config)?;
        let text = text.trim_start_matches('\u{feff}');
        let mut document: DocumentMut = text.parse().context("config.toml has a mistake")?;
        change(&mut document)?;
        let text = document.to_string();
        let base = self.config.parent().unwrap_or(Path::new("."));
        Config::parse(&text, base)?;
        // Never leaves half a file behind.
        let draft = self.config.with_extension("toml.new");
        std::fs::write(&draft, text)?;
        std::fs::rename(&draft, &self.config).context("cannot replace config.toml")
    }
}

fn set_model_args(document: &mut DocumentMut, name: &str, args: &[String]) -> Result<()> {
    let llama = document["llama"].as_table_mut().context("no [llama]")?;
    let models = llama
        .entry("models")
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
    let models = models
        .as_array_of_tables_mut()
        .context("models must be written as [[llama.models]]")?;
    let args = value(args.iter().collect::<Array>());
    let known = |table: &&mut Table| table.get("name").and_then(Item::as_str) == Some(name);
    if let Some(table) = models.iter_mut().find(known) {
        table["args"] = args;
    } else {
        let mut table = Table::new();
        table["name"] = value(name);
        table["args"] = args;
        models.push(table);
    }
    Ok(())
}

/// Models with a path in the config first, in their order, then the model folder by name.
fn list(llama: &Llama, problems: &mut Vec<String>) -> Vec<Model> {
    let mut found = Vec::new();
    if let Some(dir) = &llama.models_dir {
        if dir.is_dir() {
            scan(dir, 4, &mut found, problems);
        } else {
            problems.push(format!("models_dir does not exist: {}", dir.display()));
        }
    }
    found.sort_by_key(|model| model.name.to_lowercase());

    let mut models = Vec::new();
    for entry in &llama.models {
        let Some(path) = &entry.path else {
            // Extra settings for a model from the folder. It keeps its place in the list, so
            // changing its settings does not make it the default.
            match found.iter_mut().find(|model| model.name == entry.name) {
                Some(model) => {
                    model.args = entry.args.clone();
                    model.mmproj = entry.mmproj.clone().or(model.mmproj.take());
                }
                None => problems.push(format!("{}: not in models_dir", entry.name)),
            }
            continue;
        };
        found.retain(|model| model.path != *path);
        models.push(Model {
            name: entry.name.clone(),
            path: path.clone(),
            mmproj: entry.mmproj.clone(),
            args: entry.args.clone(),
            size: size(path),
        });
    }
    models.extend(found);
    models.retain(|model| {
        let files = [Some(&model.path), model.mmproj.as_ref()];
        let missing = files.into_iter().flatten().find(|file| !file.is_file());
        if let Some(file) = missing {
            problems.push(format!(
                "{}: file is missing: {}",
                model.name,
                file.display()
            ));
        }
        missing.is_none()
    });
    let mut names = HashSet::new();
    models.retain(|model| {
        let new = names.insert(model.name.clone());
        if !new {
            problems.push(format!("two models are called {}", model.name));
        }
        new
    });
    models
}

fn scan(dir: &Path, depth: usize, found: &mut Vec<Model>, problems: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let (mut here, mut projectors) = (Vec::new(), Vec::new());
    for path in paths {
        if path.is_dir() {
            if depth > 0 {
                scan(&path, depth - 1, found, problems);
            }
            continue;
        }
        let Some(stem) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".gguf"))
        else {
            continue;
        };
        let lower = stem.to_lowercase();
        if lower.contains("mmproj") {
            projectors.push(path);
            continue;
        }
        // Draft heads for speculative decoding are not models of their own.
        if lower.starts_with("mtp-") {
            continue;
        }
        let name = match shard(stem) {
            Some((name, 1, count)) => {
                let missing =
                    (1..=count).any(|n| !path.with_file_name(shard_name(name, n, count)).is_file());
                if missing {
                    problems.push(format!("{name}: not all {count} parts are there yet"));
                    continue;
                }
                name
            }
            Some(_) => continue,
            None => stem,
        };
        here.push(Model {
            name: name.to_owned(),
            size: size(&path),
            path: path.clone(),
            mmproj: None,
            args: Vec::new(),
        });
    }
    // With several models in one folder we cannot tell whose projector it is.
    if let [model] = &mut here[..] {
        model.mmproj = projectors.into_iter().next();
    }
    found.extend(here);
}

/// Splits `name-00001-of-00003`.
fn shard(stem: &str) -> Option<(&str, u32, u32)> {
    let (rest, count) = stem.rsplit_once("-of-")?;
    let (name, number) = rest.rsplit_once('-')?;
    let parse = |text: &str| (text.len() == 5).then(|| text.parse().ok()).flatten();
    Some((name, parse(number)?, parse(count)?))
}

fn shard_name(name: &str, number: u32, count: u32) -> String {
    format!("{name}-{number:05}-of-{count:05}.gguf")
}

/// Bytes on disk, counting every part.
fn size(path: &Path) -> u64 {
    let length = |path: &Path| std::fs::metadata(path).map_or(0, |data| data.len());
    match path.file_stem().and_then(|stem| shard(stem.to_str()?)) {
        Some((name, _, count)) => (1..=count)
            .map(|n| length(&path.with_file_name(shard_name(name, n, count))))
            .sum(),
        None => length(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(files: &[&str]) -> Self {
            let root = std::env::temp_dir().join(format!("gateway-test-{}", uuid::Uuid::new_v4()));
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "12345").unwrap();
            }
            Self(root)
        }

        fn models(&self, llama: &str) -> Models {
            let text = format!(
                "[server]\nlisten = \"127.0.0.1:1\"\n\n# keep me\n[llama]\nexe = 'exe'\n{llama}\n\n[comfy]\nurl = \"http://x\" # and me\n"
            );
            let path = self.0.join("config.toml");
            std::fs::write(&path, &text).unwrap();
            Models::new(path, Config::parse(&text, &self.0).unwrap().llama)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(snapshot: &Snapshot) -> Vec<&str> {
        snapshot.models.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn finds_downloaded_models() {
        let folder = Folder::new(&[
            "exe",
            "m/a/alpha.gguf",
            "m/a/mmproj-F16.gguf",
            "m/a/mtp-alpha.gguf",
            "m/big-00001-of-00002.gguf",
            "m/big-00002-of-00002.gguf",
            "m/half-00001-of-00002.gguf",
            "m/loading.gguf.part",
        ]);
        let snapshot = folder.models("models_dir = 'm'").snapshot();
        assert_eq!(names(&snapshot), ["alpha", "big"]);
        assert!(snapshot.models[0].mmproj.is_some());
        assert_eq!(snapshot.models[1].size, 10);
        assert_eq!(snapshot.problems.len(), 1, "{:?}", snapshot.problems);
        assert_eq!(snapshot.default_model().unwrap().name, "alpha");
    }

    #[test]
    fn page_changes_keep_the_rest_of_the_config() {
        let folder = Folder::new(&["exe", "m/a.gguf", "m/b.gguf"]);
        let models = folder.models("models_dir = 'm'\nargs = [\"--ctx-size\", \"1\"]");
        models.set_default("b").unwrap();
        models
            .set_args("b", &["--temp".into(), "0.5".into()])
            .unwrap();
        models
            .set_args("b", &["--temp".into(), "0.7".into()])
            .unwrap();
        let snapshot = models.snapshot();
        assert_eq!(snapshot.problems, Vec::<String>::new());
        assert_eq!(names(&snapshot), ["a", "b"]);
        let model = snapshot.default_model().unwrap();
        assert_eq!(
            (model.name.as_str(), &model.args[1]),
            ("b", &"0.7".to_owned())
        );
        let args = snapshot.launch(model).args;
        assert!(args.ends_with(&["--ctx-size", "1", "--temp", "0.7"].map(OsString::from)));
        let text = std::fs::read_to_string(&models.config).unwrap();
        assert!(
            text.contains("# keep me") && text.contains("# and me"),
            "{text}"
        );
        assert_eq!(text.matches("[[llama.models]]").count(), 1);
        assert!(
            models
                .set_args("b", &["--port".into(), "1".into()])
                .is_err()
        );
    }

    #[test]
    fn a_mistake_keeps_the_last_good_settings() {
        let folder = Folder::new(&["exe", "m/a.gguf"]);
        let models = folder.models("models_dir = 'm'");
        assert_eq!(names(&models.snapshot()), ["a"]);
        std::fs::write(&models.config, "[llama").unwrap();
        let snapshot = models.snapshot();
        assert_eq!(names(&snapshot), ["a"]);
        assert_eq!(snapshot.problems.len(), 1);
        assert!(models.set_default("a").is_err());
    }
}
