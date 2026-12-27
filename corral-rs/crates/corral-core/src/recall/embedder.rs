//! Local-first pluggable embedding provider for Corral Agent Recall.
//!
//! Default backend: pure-Rust `model2vec-rs` static multilingual embeddings
//! (`minishlab/blink-multilingual-64M`), cached under `~/.cache/corral/models/`
//! (isolated from global `HF_HOME` so unmounted external drives never break recall).
//!
//! Zero ONNX, zero Python, zero Docker, and zero network calls on query path.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use model2vec_rs::model::{StaticModel, StaticTokenizer};
use serde::{Deserialize, Serialize};

use crate::paths;

use super::store::l2_normalize;

pub const DEFAULT_LOCAL_MODEL_ID: &str = "minishlab/blink-multilingual-64M";

/// Embedding backend configuration (loaded from `~/.config/corral/recall.json` or env).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecallEmbeddingConfig {
    /// `"local"` (default) or `"none"`.
    #[serde(default = "default_backend")]
    pub backend: String,
    /// Model identifier (default `"minishlab/blink-multilingual-64M"`).
    #[serde(default = "default_model_id")]
    pub model_id: String,
    /// Optional explicit directory containing `model.safetensors`, `tokenizer.json`, `config.json`.
    #[serde(default)]
    pub local_model_dir: Option<PathBuf>,
}

fn default_backend() -> String {
    "local".to_string()
}

fn default_model_id() -> String {
    DEFAULT_LOCAL_MODEL_ID.to_string()
}

impl Default for RecallEmbeddingConfig {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            model_id: default_model_id(),
            local_model_dir: None,
        }
    }
}

impl RecallEmbeddingConfig {
    /// Loads config from `~/.config/corral/recall.json`, overridden by `CORRAL_RECALL_*` env vars.
    pub fn load() -> Self {
        let mut cfg = std::fs::read_to_string(paths::recall_config_path())
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default();

        if let Some(b) = paths::corral_env("RECALL_EMBEDDING_BACKEND") {
            let trimmed = b.trim();
            if !trimmed.is_empty() {
                cfg.backend = trimmed.to_ascii_lowercase();
            }
        }
        if let Some(m) = paths::corral_env("RECALL_EMBEDDING_MODEL") {
            let trimmed = m.trim();
            if !trimmed.is_empty() {
                cfg.model_id = trimmed.to_string();
            }
        }
        if let Some(d) = paths::corral_env("RECALL_LOCAL_MODEL_DIR") {
            let trimmed = d.trim();
            if !trimmed.is_empty() {
                cfg.local_model_dir = Some(PathBuf::from(trimmed));
            }
        }
        cfg
    }

    /// Directory inside `~/.cache/corral/models/` where this model's files are stored.
    pub fn resolved_local_dir(&self) -> PathBuf {
        if let Some(ref custom) = self.local_model_dir {
            return custom.clone();
        }
        let slug = self.model_id.replace('/', "__");
        paths::models_cache_dir().join(slug)
    }

    pub fn is_disabled(&self) -> bool {
        matches!(
            self.backend.to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled" | "lexical"
        )
    }
}

/// Pluggable embedding provider trait.
pub trait EmbeddingProvider: Send + Sync {
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
    fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let mut out = self.embed_batch(&[text.to_string()])?;
        out.pop()
            .context("embedding provider returned empty batch for query")
    }
}

/// Pure-Rust local `model2vec-rs` static multilingual embedding provider.
pub struct LocalModel2VecProvider {
    model_id: String,
    dim: usize,
    model: StaticModel,
}

fn has_local_model_files(dir: &Path) -> bool {
    dir.join("model.safetensors").is_file()
        && dir.join("tokenizer.json").is_file()
        && dir.join("config.json").is_file()
}

/// Searches standard HuggingFace cache snapshot directories inside `hf_root` for a model repo.
fn find_hf_snapshot_dir(hf_root: &Path, model_id: &str) -> Option<PathBuf> {
    let repo_dir_name = format!("models--{}", model_id.replace('/', "--"));
    let snapshots = hf_root.join("hub").join(repo_dir_name).join("snapshots");
    let entries = std::fs::read_dir(snapshots).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && has_local_model_files(&p) {
            return Some(p);
        }
    }
    None
}

/// Resolves a locally cached model directory without triggering any network download.
fn resolve_cached_model_dir(cfg: &RecallEmbeddingConfig) -> Option<PathBuf> {
    if cfg.is_disabled() {
        return None;
    }
    let direct_dir = cfg.resolved_local_dir();
    if has_local_model_files(&direct_dir) {
        return Some(direct_dir);
    }
    let corral_hf_home = paths::models_cache_dir().join("hf-cache");
    find_hf_snapshot_dir(&corral_hf_home, &cfg.model_id)
}

#[derive(Debug)]
struct FastSafetensorsF32Header {
    data_base: u64,
    rows: usize,
    cols: usize,
}

/// Parses only the small JSON header of `model.safetensors` to enable O(tokens) seek-based
/// row reads on query paths instead of deserializing the full 244 MB embedding table into RAM.
/// Returns `Ok(None)` when the file uses non-F32 dtype or auxiliary `weights`/`mapping` tensors
/// so callers can seamlessly fall back to `StaticModel::from_pretrained`.
fn parse_f32_embeddings_header(file: &mut File) -> Result<Option<FastSafetensorsF32Header>> {
    let mut len_buf = [0u8; 8];
    file.read_exact(&mut len_buf)
        .context("failed to read safetensors header length")?;
    let header_len = u64::from_le_bytes(len_buf);
    if header_len == 0 || header_len > 16 * 1024 * 1024 {
        return Ok(None);
    }
    let mut hdr_bytes = vec![0u8; header_len as usize];
    file.read_exact(&mut hdr_bytes)
        .context("failed to read safetensors header")?;
    let hdr: serde_json::Value =
        serde_json::from_slice(&hdr_bytes).context("failed to parse safetensors header JSON")?;
    let Some(obj) = hdr.as_object() else {
        return Ok(None);
    };
    // Weighted or mapped quantized models need full StaticModel semantics.
    if obj.contains_key("weights") || obj.contains_key("mapping") {
        return Ok(None);
    }
    let tensor = obj
        .get("embeddings")
        .or_else(|| obj.get("0"))
        .or_else(|| obj.get("embedding.weight"));
    let Some(tensor) = tensor else {
        return Ok(None);
    };
    if tensor.get("dtype").and_then(|v| v.as_str()) != Some("F32") {
        return Ok(None);
    }
    let shape = tensor.get("shape").and_then(|v| v.as_array());
    let offsets = tensor.get("data_offsets").and_then(|v| v.as_array());
    let (Some(shape), Some(offsets)) = (shape, offsets) else {
        return Ok(None);
    };
    if shape.len() != 2 || offsets.len() != 2 {
        return Ok(None);
    }
    let rows = shape[0].as_u64().unwrap_or(0) as usize;
    let cols = shape[1].as_u64().unwrap_or(0) as usize;
    let data_start = offsets[0].as_u64().unwrap_or(0);
    let data_end = offsets[1].as_u64().unwrap_or(0);
    if rows == 0 || cols == 0 || data_end.saturating_sub(data_start) < (rows * cols * 4) as u64 {
        return Ok(None);
    }
    Ok(Some(FastSafetensorsF32Header {
        data_base: 8 + header_len + data_start,
        rows,
        cols,
    }))
}

/// Pools token embeddings directly from an F32 `model.safetensors` file using `seek` + `read_exact`.
fn pool_f32_rows_from_file(
    file: &mut File,
    hdr: &FastSafetensorsF32Header,
    token_ids: &[u32],
) -> Result<Vec<f32>> {
    let cols = hdr.cols;
    let mut sum = vec![0.0f32; cols];
    let mut row_bytes = vec![0u8; cols * 4];
    let row_stride = (cols * 4) as u64;
    let mut count = 0usize;

    for &tid in token_ids {
        let idx = tid as usize;
        if idx >= hdr.rows {
            continue;
        }
        let offset = hdr.data_base + (idx as u64) * row_stride;
        file.seek(SeekFrom::Start(offset))
            .context("failed to seek embedding row")?;
        file.read_exact(&mut row_bytes)
            .context("failed to read embedding row")?;
        for (dst, &chunk) in sum.iter_mut().zip(row_bytes.as_chunks::<4>().0) {
            *dst += f32::from_le_bytes(chunk);
        }
        count += 1;
    }

    if count > 0 {
        let inv = 1.0 / (count as f32);
        for v in &mut sum {
            *v *= inv;
        }
        l2_normalize(&mut sum);
    }
    Ok(sum)
}

type CachedTokenizerEntry = Option<(PathBuf, Arc<StaticTokenizer>)>;
static CACHED_TOKENIZER: OnceLock<Mutex<CachedTokenizerEntry>> = OnceLock::new();

fn load_cached_tokenizer(dir: &Path) -> Result<Arc<StaticTokenizer>> {
    let cache = CACHED_TOKENIZER.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((ref cached_dir, ref tok)) = *guard {
            if cached_dir == dir {
                return Ok(Arc::clone(tok));
            }
        }
    }
    let tok = Arc::new(
        StaticTokenizer::from_file(dir.join("tokenizer.json"))
            .with_context(|| format!("failed to load tokenizer.json in {}", dir.display()))?,
    );
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((dir.to_path_buf(), Arc::clone(&tok)));
    }
    Ok(tok)
}

impl LocalModel2VecProvider {
    /// Fast batch embedding path that reads only the queried token rows from
    /// `model.safetensors` (~10 KB I/O per text instead of deserializing the full 256 MB table)
    /// and caches `tokenizer.json` once per process.
    /// Strictly offline: returns `Ok(None)` if the model is disabled or not cached locally.
    pub fn embed_texts_fast(
        cfg: &RecallEmbeddingConfig,
        texts: &[&str],
    ) -> Result<Option<Vec<Vec<f32>>>> {
        if texts.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let Some(dir) = resolve_cached_model_dir(cfg) else {
            return Ok(None);
        };

        let mut file = File::open(dir.join("model.safetensors"))
            .with_context(|| format!("failed to open model.safetensors in {}", dir.display()))?;
        let Some(hdr) = parse_f32_embeddings_header(&mut file)? else {
            let full = Self::load_from_dir(&cfg.model_id, &dir)?;
            let owned: Vec<String> = texts.iter().map(|s| (*s).to_string()).collect();
            return full.embed_batch(&owned).map(Some);
        };

        let cfg_bytes = std::fs::read(dir.join("config.json"))
            .with_context(|| format!("failed to read config.json in {}", dir.display()))?;
        let cfg_json: serde_json::Value =
            serde_json::from_slice(&cfg_bytes).context("failed to parse config.json")?;
        let max_length = cfg_json
            .get("max_length")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .or(Some(512));

        let tokenizer = load_cached_tokenizer(&dir)?;
        let mut out = Vec::with_capacity(texts.len());
        for text in texts {
            let token_ids = tokenizer.tokenize(text, max_length);
            out.push(pool_f32_rows_from_file(&mut file, &hdr, &token_ids)?);
        }
        Ok(Some(out))
    }

    /// Fast single-query embedding path delegating to `embed_texts_fast`.
    /// Strictly offline: returns `Ok(None)` if the model is not cached locally.
    pub fn embed_query_fast(cfg: &RecallEmbeddingConfig, text: &str) -> Result<Option<Vec<f32>>> {
        Ok(Self::embed_texts_fast(cfg, &[text])?.and_then(|mut v| v.pop()))
    }

    /// Attempts to load the local model from Corral's cache directory.
    ///
    /// - If `allow_download == false` (query path): strictly offline, returns `Ok(None)` if not cached.
    /// - If `allow_download == true` (index path): downloads once into `~/.cache/corral/models/hf-cache`
    ///   (isolated from user's `HF_HOME`) and caches it for all future offline runs.
    pub fn try_load(cfg: &RecallEmbeddingConfig, allow_download: bool) -> Result<Option<Self>> {
        if cfg.is_disabled() {
            return Ok(None);
        }

        // 1. Check direct local directory (e.g. ~/.cache/corral/models/<slug>/)
        let direct_dir = cfg.resolved_local_dir();
        if has_local_model_files(&direct_dir) {
            return Self::load_from_dir(&cfg.model_id, &direct_dir).map(Some);
        }

        // 2. Check Corral's isolated HF cache (~/.cache/corral/models/hf-cache)
        let corral_hf_home = paths::models_cache_dir().join("hf-cache");
        if let Some(snap_dir) = find_hf_snapshot_dir(&corral_hf_home, &cfg.model_id) {
            return Self::load_from_dir(&cfg.model_id, &snap_dir).map(Some);
        }

        if !allow_download {
            return Ok(None);
        }

        // 3. One-time download into Corral's isolated cache directory
        std::fs::create_dir_all(&corral_hf_home).with_context(|| {
            format!(
                "failed to create Corral model cache dir {}",
                corral_hf_home.display()
            )
        })?;

        // Temporarily point HF_HOME to Corral's isolated cache so external/unmounted HF_HOME
        // never interferes with hf-hub downloads.
        let prev_hf_home = std::env::var_os("HF_HOME");
        let prev_xet = std::env::var_os("HF_HUB_DISABLE_XET");
        std::env::set_var("HF_HOME", &corral_hf_home);
        std::env::set_var("HF_HUB_DISABLE_XET", "1");

        let loaded = StaticModel::from_pretrained(&cfg.model_id, None, Some(true), None);

        match prev_hf_home {
            Some(v) => std::env::set_var("HF_HOME", v),
            None => std::env::remove_var("HF_HOME"),
        }
        match prev_xet {
            Some(v) => std::env::set_var("HF_HUB_DISABLE_XET", v),
            None => std::env::remove_var("HF_HUB_DISABLE_XET"),
        }

        let model = loaded.with_context(|| {
            format!(
                "failed to download/load local model '{}' into {}",
                cfg.model_id,
                corral_hf_home.display()
            )
        })?;
        let dim = model.dim();
        Ok(Some(Self {
            model_id: cfg.model_id.clone(),
            dim,
            model,
        }))
    }

    /// Loads a model strictly from a local directory containing safetensors + tokenizer + config.
    pub fn load_from_dir(model_id: &str, dir: &Path) -> Result<Self> {
        let model = StaticModel::from_pretrained(dir, None, Some(true), None)
            .with_context(|| format!("failed to load local model from {}", dir.display()))?;
        let dim = model.dim();
        Ok(Self {
            model_id: model_id.to_string(),
            dim,
            model,
        })
    }
}

impl EmbeddingProvider for LocalModel2VecProvider {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut vecs = self.model.encode(texts);
        for v in &mut vecs {
            l2_normalize(v);
        }
        Ok(vecs)
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let mut v = self.model.encode_single(text);
        l2_normalize(&mut v);
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn fast_safetensors_seek_pools_and_normalizes_exact_rows() {
        let dir =
            std::env::temp_dir().join(format!("corral-fast-embed-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("model.safetensors");

        // 3 rows x 4 cols F32 matrix
        let rows: [[f32; 4]; 3] = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 3.0, 4.0, 0.0],
            [2.0, 0.0, 0.0, 2.0],
        ];
        let header = serde_json::json!({
            "embeddings": {
                "dtype": "F32",
                "shape": [3, 4],
                "data_offsets": [0, 3 * 4 * 4]
            }
        });
        let hdr_bytes = serde_json::to_vec(&header).unwrap();
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&(hdr_bytes.len() as u64).to_le_bytes())
                .unwrap();
            f.write_all(&hdr_bytes).unwrap();
            for row in &rows {
                for &v in row {
                    f.write_all(&v.to_le_bytes()).unwrap();
                }
            }
        }

        let mut f = File::open(&path).unwrap();
        let hdr = parse_f32_embeddings_header(&mut f).unwrap().unwrap();
        assert_eq!(hdr.rows, 3);
        assert_eq!(hdr.cols, 4);

        // Pool rows 0 and 2 -> mean [1.5, 0.0, 0.0, 1.0] -> L2 normalized
        let pooled = pool_f32_rows_from_file(&mut f, &hdr, &[0, 2]).unwrap();
        let mut expected = vec![1.5f32, 0.0, 0.0, 1.0];
        l2_normalize(&mut expected);
        for (a, b) in pooled.iter().zip(expected.iter()) {
            assert!((a - b).abs() < 1e-6, "got {a}, expected {b}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embed_texts_fast_returns_normalized_batch_when_model_cached() {
        let cfg = RecallEmbeddingConfig::load();
        if resolve_cached_model_dir(&cfg).is_none() {
            return;
        }
        let batch = LocalModel2VecProvider::embed_texts_fast(
            &cfg,
            &[
                "右膝盖轻伤，近期跑步单次不超过 10 公里",
                "明天去公园慢跑 15km 合适吗",
            ],
        )
        .unwrap()
        .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].len(), batch[1].len());
        for vec in &batch {
            let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-4, "expected unit norm, got {norm}");
        }
    }
}
