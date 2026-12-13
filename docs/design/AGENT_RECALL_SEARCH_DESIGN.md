# Corral Agent 会话混合检索引擎设计（`corral recall`）

> 状态：已定稿并完成 M1 + M2 + M3 全流程实现与自审 · 更新日期：2026-12-13  
> 适用范围：`~/Codes/Corral/cli/corral-rs`（`corral-core::recall`、`corral-cli`、`corral-daemon`）  
> 架构边界：严格遵循 `Corral → SeshKit` 单向依赖；本引擎消费 Corral 派生缓存 `~/.cache/corral/search-index.sqlite3`（只读）与 `sidebar-snapshot.json` / `titles.json`，绝不重复实现 SeshKit 运行时解析器。

---

## 1. 背景与定位

Corral 现有的 `corral search` 面向人工浏览与子串过滤（`AND` 严格字面匹配、无排序、无分块、无语义召回）。当 AI Agent 在开始新任务或排查历史故障时，需要从数千条跨运行时的历史会话中检索：

1. **相似历史任务与已落地决策**（中英文混写、跨语言查询、概念改写）。
2. **踩坑点、根因定位与修复路径**（`--pitfalls` 坑点加权）。
3. **精确报错码、符号名、文件名与 CLI 参数**（不能被向量噪声淹没）。

### 真实语料画像（本机实测，4,980 条会话）

- 来源：`~/.cache/corral/search-index.sqlite3`（29 MB 压缩体：`codex` 1,787 / `opencode` 1,325 / `pi` 793 / `cursor` 669 / `antigravity` 395 / `claude` 11）。
- 语言分布：抽样 600 条会话中 **99.0%** 为中英代码混排，平均 26.1 行 / 7,376 字符。
- 规模：全量按 Turn-Pair 切块后约 **26,956 chunks**。

---

## 2. 实验验证基线（选型依据）

在真实语料 158 条会话（1,050 chunks）+ 20 条 5 类 Agent 查询（Exp 1）及 6 条零字面重叠中文改写查询（Exp 2）上的实测对比：

| 方案 | Exp1 Hit@1 | Exp1 R@3 | Exp1 R@10 | Exp1 MRR@10 | `cross_lingual` MRR | `pitfall_recall` MRR | 编码吞吐（M1 Pro CPU） | 查询延迟 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `M0` 现网字面 AND | 20.0% | — | 20.0% | 0.200 | 0.000 | 0.000 | — | 0.5 ms |
| `M1` FTS5 unicode61 | 50.0% | — | 55.0% | 0.525 | — | — | — | 0.1 ms |
| `M2` **CJK+Code BM25（分块）** | 85.0% | 95.0% | 100.0% | 0.908 | 0.667 | 1.000 | ~1,500 chunks/s | 1.2 ms（全量 p50 19.7 ms） |
| `M5` Dense（`bge-small-zh-v1.5` 单语） | 65.0% | — | 85.0% | 0.715 | **0.077** | — | 6.9 chunks/s（ONNX） | — |
| `M8` Hybrid（BM25 + `bge-small-zh`） | 75.0% | 90.0% | 100.0% | 0.834 | 0.296 | — | 6.9 chunks/s | — |
| `M11` 两阶段（BM25 Top20 + 在线 bge 重排） | 85.0% | 100.0% | 100.0% | 0.917 | — | — | — | 3,141 ms |
| **本地优先 Dense（`blink-multilingual-64M`）** | **85.0%** | **95.0%** | **100.0%** | **0.900** | **1.000** | **1.000** | **294 chunks/s（Python）/ Rust Rayon 更快** | <10 ms |
| **本地优先 Hybrid（BM25 + `blink-multilingual-64M` RRF）** | **85.0%** | **100.0%** | **100.0%** | **0.917** | **0.833** | **1.000** | 纯 Rust 零 ONNX / 零 Python | **<30 ms** |

关键结论：
1. **单语中文向量会毒化跨语言查询**：`bge-small-zh-v1.5` 让 `cross_lingual` 从 0.667 跌到 0.077；必须采用多语言向量模型。
2. **ONNX Transformer 在 M1 Pro 上无法支撑全量秒级回填**：`CoreMLExecutionProvider` 仅卸载 6/40 节点，CPU 仅 6.9 chunks/s（27k chunks 需 ~60 分钟）。
3. **纯 Rust `model2vec-rs` + `minishlab/blink-multilingual-64M`（256 维多语言静态向量）** 彻底解决本地吞吐与跨语言召回：`cross_lingual = 1.000`、`pitfall_recall = 1.000`，与 CJK+Code BM25 融合后达到 **R@3 = 100%、MRR@10 = 0.917**，全量回填仅需数秒，且零外部进程依赖。
4. **Exp 2 零字面重叠改写边界**：静态向量在纯同义改写上 R@10 = 100%（Hit@1 = 33.3%），若未来需要极致零字面重叠改写精度，可通过 `EmbeddingProvider` 接口可选接入本地 Ollama / MLX 或网关上下文模型，默认保持纯本地零依赖。

---

## 3. 系统架构与数据流

数据流向：

`~/.cache/corral/search-index.sqlite3`（只读 `CB01` 压缩消息） + `sidebar-snapshot.json` / `titles.json`  
→ `corral-core::recall::chunker`（Turn-Pair 语义切块 + 坑点信号标注）  
→ `corral-core::recall::tokenizer`（CJK Bigram + Code 驼峰/蛇形双流分词）  
→ `corral-core::recall::embedder`（纯 Rust `model2vec-rs` 本地多语言向量 + int8 标量量化）  
→ `~/.cache/corral/agent-search-v1.sqlite3`（SQLite WAL：FTS5 + int8 向量表）  
→ `corral-core::recall::ranker`（查询意图分类 + 自适应门控 RRF + MaxSim + 坑点/时效加权）  
→ `corral recall`（JSON / TSV / Text 输出，附带 `next_command`）

### 模块划分（`crates/corral-core/src/recall/`）

- `tokenizer.rs`：CJK + Code 双流分词器与 `QueryProfile` 意图分类器（`ExactSymbol` / `Mixed` / `Conceptual`）。
- `chunker.rs`：Turn-Pair 切块器（`MAX_CHUNK_CHARS = 1200`、`OVERLAP_CHARS = 150`）、`detect_pitfall` 中英双语坑点检测器、`compact_snippet`。
- `embedder.rs`：本地优先 `EmbeddingProvider` trait 与 `LocalModel2VecProvider`（`model2vec-rs`，模型缓存隔离在 `~/.cache/corral/models/`，避免受宿主机外部盘 `HF_HOME` 影响；查询路径严格离线不触发下载）。
- `store.rs`：SQLite WAL 持久化、FTS5 检索、int8 向量量化与点积扫描。
- `ranker.rs`：MaxSim（`s1 + 0.15 * s2`）会话聚合、查询自适应权重 RRF、时效微调与 `--pitfalls` 加权。
- `mod.rs`：`RecallEngine` 统一入口（`index_incremental`、`search`、`stats`）。

---

## 4. 存储 Schema 与并发契约

- 数据库路径：`~/.cache/corral/agent-search-v1.sqlite3`（受 `CORRAL_CACHE_DIR` / `XDG_CACHE_HOME` 控制）。
- 模型缓存路径：`~/.cache/corral/models/<model-slug>/` 与 `~/.cache/corral/models/hf-cache/`（独立于全局 `HF_HOME`）。
- 可选配置文件：`~/.config/corral/recall.json`（及环境变量 `CORRAL_RECALL_EMBEDDING_BACKEND` / `CORRAL_RECALL_EMBEDDING_MODEL` / `CORRAL_RECALL_LOCAL_MODEL_DIR`）。
- 并发契约：
  - 写路径：`PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;` + `busy_timeout = 3000ms` + `BEGIN IMMEDIATE`。
  - 读路径（所有 `corral recall <query>` 与 `status`）：严格 `OpenFlags::SQLITE_OPEN_READ_ONLY`。

### 表结构

1. `recall_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)`：`schema_version`、`embed_model_id`、`embed_dim`、`last_indexed_at`。
2. `recall_sessions(session_key PRIMARY KEY, runtime, session_id, project_path, title, updated_at, source_signature, chunk_count, indexed_at)`：按 `source_signature` 做增量跳过。
3. `recall_chunks(chunk_id AUTOINCREMENT, session_key, chunk_index, start_line, end_line, role_summary, snippet, full_text, has_pitfall, content_hash)`：`ON DELETE CASCADE`。
4. `recall_fts`（FTS5 虚表）：`chunk_id UNINDEXED, session_key UNINDEXED, title_tokens, body_tokens`，`bm25(recall_fts, 0.0, 0.0, 2.5, 1.0)` 标题 2.5× 权重。
5. `recall_vectors(chunk_id PRIMARY KEY, model_id, dim, scale, vec_q8 BLOB)`：256 维 int8 量化每块仅 256 字节（27,000 块仅 **~6.9 MB**），余弦误差 `< 0.001`，纯 Rust 全表扫描约 3–8 ms。

---

## 5. 排序与降级策略

### 查询意图自适应权重（`QueryProfile`）

| 意图类别 | 判定特征 | `(w_bm25, w_dense)` |
|---|---|---|
| `exact_symbol` | 含下划线/路径/双冒号/CLI flag/驼峰/全大写常量且占比高 | `(1.6, 0.4)` |
| `mixed` | 中英文技术术语混排（默认最常见） | `(1.2, 0.8)` |
| `conceptual` | 纯中文自然语言或长英文概念描述、无代码符号 | `(0.9, 1.1)` |

### 融合与后置修饰

1. 会话级聚合：`session_score = max_chunk + 0.15 * second_max_chunk`。
2. 加权 RRF：`RRF(s) = w_bm25 / (60 + rank_bm25) + w_dense / (60 + rank_dense)`。
3. 时效微调：`× (1.0 + 0.08 * exp(-age_days / 30.0))`（温和偏好近期记录，不淹没高相关老记录）。
4. 坑点加权：启用 `--pitfalls` 且命中块 `has_pitfall == 1` 时 `× 1.15`。
5. 优雅降级：若向量尚未构建或本地模型未缓存，`corral recall` 在查询路径绝不阻塞联网下载，自动降级为 `lexical`（CJK+Code BM25）并在 `hint` 字段提示运行 `corral recall index`。

---

## 6. CLI 契约（`corral recall`）

```bash
# 1. 构建 / 增量更新本地混合索引（首次下载 blink-multilingual-64M 到 ~/.cache/corral/models/）
corral recall index [--lexical-only] [--force] [--no-download] [--json]

# 2. 查看索引状态
corral recall status [--json | --format tsv]

# 3. Agent 混合检索（默认 hybrid，自动按查询意图调整 BM25/Dense 权重）
corral recall "App Store 审核隐私声明沙盒权限被打回" --pitfalls --top 5 --json
corral recall "CoreMLExecutionProvider" --mode hybrid --runtime codex --project Corral --since 30d
corral recall "sqlite locked busy_timeout" --mode lexical --format tsv
```

JSON 返回结构遵循 `corral-cli` 统一 envelope（`ok` / `data` / `meta`），每条命中包含 `session_key`、`runtime`、`title`、`project_path`、`score`、`bm25_rank`、`dense_rank`、`dense_cosine`、`match_reasons`、`top_chunks`（含行号区间、`has_pitfall` 标记与摘录）及可直接执行的 `next_command`（`corral show <session_key> --top 20`）。

---

## 7. 演进路线（Milestones）

- **M1（已完成）**：`corral-core::recall` FTS5 CJK+Code 双流分词、Turn-Pair 切块、坑点检测、`agent-search-v1.sqlite3` 持久化、`corral recall` CLI（JSON/TSV/Text）。
- **M2（已完成）**：纯 Rust `model2vec-rs`（`minishlab/blink-multilingual-64M`）本地向量生成、int8 量化存储与全量扫描、查询自适应门控 RRF + MaxSim + 坑点/时效加权、离线降级。
- **M3（已完成）**：
  - `corral-daemon::recall_indexer` 后台低频增量索引（每 60s、单轮限额 32 会话 / 512 chunks、`allow_model_download = false`、`AtomicBool` 防重入与 panic 隔离，支持 `CORRAL_DISABLE_RECALL_INDEX=1` 关闭）；
  - `corral-cli` `describe_catalog.rs` 已注册 `recall`（17 项参数 Schema）；
  - `~/Codes/Corral/cli/docs/SKILL.md` 与 `~/.config/agentsync/skills/corral/SKILL.md` 已同步引导各 Agent 优先使用 `corral recall --pitfalls --json`；
  - 后续可选增强：如需针对纯同义零字面重叠中文改写进一步拉高 Hit@1，可通过 `EmbeddingProvider` trait 可选接入本地 Ollama / MLX 上下文 Embedding 模型。
