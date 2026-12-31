use anyhow::{Context, Result, bail};
use ipnet::IpNet;
use serde::Deserialize;
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub llama: Llama,
    pub comfy: Comfy,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub listen: SocketAddr,
    /// Who may connect, besides this computer: networks ("192.168.0.0/16") or single addresses.
    #[serde(default = "default_allow")]
    pub allow: Vec<Network>,
    #[serde(default = "default_max_queue")]
    pub max_queue: usize,
    #[serde(default = "default_workflows")]
    pub workflows_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
pub struct Network(IpNet);

impl Network {
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.0.contains(&ip.to_canonical())
    }
}

impl TryFrom<String> for Network {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let net = text.parse::<IpNet>();
        let net = net.or_else(|_| text.parse::<IpAddr>().map(IpNet::from));
        net.map(Network)
            .map_err(|_| format!("{text:?} is not an IP address or a network like 192.168.0.0/16"))
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llama {
    pub exe: PathBuf,
    #[serde(default = "default_llama_port")]
    pub port: u16,
    /// Arguments shared by every model, e.g. ["--device", "ROCm0"].
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_llama_timeout")]
    pub start_timeout_secs: u64,
    /// Unload the model after this many idle seconds. 0 keeps it loaded.
    #[serde(default = "default_idle")]
    pub idle_unload_secs: u64,
    /// Every GGUF in here can be used by its file name, without an entry in `models`.
    pub models_dir: Option<PathBuf>,
    /// Used when a request names no model. Otherwise the first entry in `models` with a `path`,
    /// then the first file in `models_dir`.
    pub default_model: Option<String>,
    #[serde(default)]
    pub models: Vec<Model>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    /// Leave out to set `args` for a model in `models_dir`.
    pub path: Option<PathBuf>,
    pub mmproj: Option<PathBuf>,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Comfy {
    pub url: String,
    /// Omit to attach to a ComfyUI that something else starts.
    pub launch: Option<Launch>,
    #[serde(default = "default_job_timeout")]
    pub job_timeout_secs: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub python: PathBuf,
    pub dir: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    /// Start ComfyUI only when something needs it, and end it once it has made images and the LLM
    /// wants the GPU. On an RX 9070 XT, Windows otherwise puts the LLM in shared memory after
    /// image jobs, which cuts it from about 80 to 10 tokens/s, even after ComfyUI's `/free`.
    #[serde(default)]
    pub on_demand: bool,
    #[serde(default = "default_comfy_timeout")]
    pub start_timeout_secs: u64,
}

/// Home networks, Headscale/Tailscale (100.64.0.0/10) and Radmin VPN (26.0.0.0/8).
fn default_allow() -> Vec<Network> {
    [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "26.0.0.0/8",
    ]
    .map(|net| Network(net.parse().expect("valid network")))
    .to_vec()
}
fn default_max_queue() -> usize {
    32
}
fn default_workflows() -> PathBuf {
    "workflows".into()
}
fn default_llama_port() -> u16 {
    18080
}
fn default_llama_timeout() -> u64 {
    300
}
fn default_idle() -> u64 {
    600
}
fn default_job_timeout() -> u64 {
    3600
}
fn default_comfy_timeout() -> u64 {
    300
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text, path.parent().unwrap_or(Path::new(".")))
            .with_context(|| format!("invalid {}", path.display()))
    }

    /// Relative paths are relative to `base`, not to wherever we were started.
    pub fn parse(text: &str, base: &Path) -> Result<Self> {
        // Some editors on Windows put an invisible mark at the start.
        let mut config: Config = toml::from_str(text.trim_start_matches('\u{feff}'))?;
        config.comfy.url = config.comfy.url.trim_end_matches('/').to_owned();
        config.server.workflows_dir = base.join(&config.server.workflows_dir);
        config.llama.exe = base.join(&config.llama.exe);
        config.llama.models_dir = config.llama.models_dir.map(|dir| base.join(dir));
        for model in &mut config.llama.models {
            model.path = model.path.take().map(|path| base.join(path));
            model.mmproj = model.mmproj.take().map(|path| base.join(path));
        }
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<()> {
        // Missing model files are reported on the page instead: they come and go.
        let mut files = vec![&self.llama.exe];
        let mut names = HashSet::new();
        for model in &self.llama.models {
            if !names.insert(&model.name) {
                bail!("duplicate model name {:?}", model.name);
            }
        }
        if let Some(launch) = &self.comfy.launch {
            files.push(&launch.python);
            files.push(&launch.dir);
        }
        for file in files {
            if !file.exists() {
                bail!("path in config does not exist: {}", file.display());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_takes_networks_and_single_addresses() {
        let allowed = |list: &[Network], ip: &str| {
            let ip = ip.parse().unwrap();
            list.iter().any(|net| net.contains(ip))
        };
        let list = default_allow();
        for ip in [
            "192.168.1.5",
            "::ffff:192.168.1.5",
            "26.245.1.2",
            "100.64.0.1",
        ] {
            assert!(allowed(&list, ip), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "2001:db8::1"] {
            assert!(!allowed(&list, ip), "{ip}");
        }
        let one = [Network::try_from("26.1.2.3".to_owned()).unwrap()];
        assert!(allowed(&one, "26.1.2.3") && !allowed(&one, "26.1.2.4"));
        assert!(Network::try_from("192.168.1.*".to_owned()).is_err());
    }
}
