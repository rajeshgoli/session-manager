//! Local models installed alongside the owner's MTPLX host.
use super::*;

pub(super) struct Profile {
    pub key: &'static str,
    pub engine: &'static str,
    program: &'static str,
    weights: &'static str,
    marker: &'static str,
    pub gb: i64,
    pub context: u64,
}

const PROFILES: &[Profile] = &[
    Profile {
        key: "inkling-2-mini",
        engine: "mlx-vlm",
        program: "vlm-env/bin/mlx_vlm.server",
        weights: "models/mini/Inkling-2-Mini-abliterated-MLX-16GB",
        marker: "models/mini/.agent-verified",
        gb: 52,
        context: 32_768,
    },
    Profile {
        key: "qwen4-35b-a3b",
        engine: "mlx-lm",
        program: "qwen-env/bin/mlx_lm.server",
        weights: "models/qwen/Qwen4-35B-A3B-abliterated-MLX-43GB",
        marker: "models/qwen/.agent-verified",
        gb: 80,
        context: 262_144,
    },
    Profile {
        key: "deepseek-v4.1-flash-e312",
        engine: "llama.cpp",
        program: "llama-b13368/llama-server",
        weights: "models/deepseek",
        marker: "models/deepseek/.agent-verified",
        gb: 155,
        context: 262_144,
    },
    Profile {
        key: "muse-glimmer-1.5-30b",
        engine: "llama.cpp",
        program: "llama-b13368/llama-server",
        weights: "models/muse/Muse-Glimmer-1.5-30B-Uncensored-Q8_0.gguf",
        marker: "models/muse/.agent-verified",
        gb: 80,
        context: 1_048_576,
    },
];
fn root() -> PathBuf {
    expand_home("~/.local/share/orca-trial")
}
pub(super) fn find(key: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.key == key)
}
impl Profile {
    // Older Start clients and saved records replay the initial 32K window.
    pub(super) fn launch_context(&self, requested: u64) -> u64 {
        if self.key == "deepseek-v4.1-flash-e312" && requested == 32_768 {
            self.context
        } else {
            requested
        }
    }
    fn installed_at(&self, dir: &Path) -> bool {
        let weights = dir.join(self.weights);
        if !dir.join(self.marker).is_file() || !dir.join(self.program).is_file() {
            return false;
        }
        if self.key == "muse-glimmer-1.5-30b" {
            return weights.is_file();
        }
        if self.engine == "llama.cpp" {
            return weights
                .join("engram/DeepSeek-V4.1-Flash-1214-engram-Q8_0.gguf_file")
                .is_file()
                && (1..=6).all(|n| {
                    weights
                        .join(format!(
                            "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-E312-{n:05}-of-00006.gguf"
                        ))
                        .is_file()
                });
        }
        let count = if self.engine == "mlx-lm" { 9 } else { 7 };
        weights.join("config.json").is_file()
            && weights.join("tokenizer.json").is_file()
            && (1..=count).all(|n| {
                weights
                    .join(format!("model-{n:05}-of-{count:05}.safetensors"))
                    .is_file()
            })
    }
    pub(super) fn check(&self) -> Result<()> {
        if !self.installed_at(&root()) {
            bail!("{} installation is incomplete or unverified", self.key)
        }
        Ok(())
    }
    pub(super) fn args(&self, port: u16, auth: &str, context: u64) -> Vec<String> {
        vec![
            "/usr/bin/python3".into(),
            "-I".into(),
            "-c".into(),
            include_str!("adapter.py").into(),
            self.key.into(),
            self.engine.into(),
            root().join(self.program).display().to_string(),
            root().join(self.weights).display().to_string(),
            port.to_string(),
            auth.into(),
            context.to_string(),
        ]
    }
}
pub(super) fn catalog(config: &LocalHostConfig) -> Vec<String> {
    if config.server != "mtplx" {
        return vec![];
    }
    let dir = root();
    let mut choices = vec![identifier(FLASH_KEY)];
    choices.extend(
        PROFILES
            .iter()
            .filter(|p| p.installed_at(&dir))
            .map(|p| p.key.to_owned()),
    );
    choices
}
pub(super) fn host_matches(server: &str, m: &ModelRecord) -> bool {
    server == m.server || (server == "mtplx" && find(&m.key).is_some_and(|p| p.engine == m.server))
}
