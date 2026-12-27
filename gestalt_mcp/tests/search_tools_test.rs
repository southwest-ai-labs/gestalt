#![allow(unsafe_code)]
#![allow(clippy::await_holding_lock)]

use gestalt_mcp::tools;
use mcp_protocol_sdk::protocol::types::ContentBlock;
use mcp_protocol_sdk::server::McpServer;
use serde_json::json;
use std::sync::Mutex;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvRestoreGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvRestoreGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        // SAFETY: callers hold ENV_LOCK before mutating process environment variables.
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        // SAFETY: callers still hold ENV_LOCK while restoring process environment variables.
        unsafe {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

async fn test_server() -> McpServer {
    let server = McpServer::new("test-search-server".into(), "1.0.0".into());
    tools::register_standard_tools(&server)
        .await
        .expect("standard tools should register");
    server
}

#[tokio::test]
async fn test_search_index_and_stats() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let dir = tempdir().expect("failed to create temp dir");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());
    let index_path = dir.path().to_string_lossy().to_string();

    // 1. Get stats initially (should be 0)
    let stats_args = Some(
        [("index_path".to_string(), json!(index_path))]
            .into_iter()
            .collect(),
    );
    let stats_result = server
        .call_tool("search_stats", stats_args.clone())
        .await
        .expect("search_stats should succeed");

    assert!(!stats_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &stats_result.content[0] {
        let stats: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            stats.get("document_count").and_then(|v| v.as_u64()),
            Some(0)
        );
    } else {
        panic!("Expected text block");
    }

    // 2. Index a document
    let index_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("doc_id".to_string(), json!("doc_abc")),
            ("doc_path".to_string(), json!("src/main.rs")),
            (
                "content".to_string(),
                json!("The quick brown fox jumps over the lazy dog"),
            ),
            ("kind".to_string(), json!("code")),
        ]
        .into_iter()
        .collect(),
    );

    let index_result = server
        .call_tool("search_index", index_args)
        .await
        .expect("search_index should succeed");

    assert!(!index_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &index_result.content[0] {
        assert!(text.contains("indexed successfully"));
    } else {
        panic!("Expected text block");
    }

    // 3. Verify stats updated to 1
    let stats_result2 = server
        .call_tool("search_stats", stats_args)
        .await
        .expect("search_stats should succeed");

    assert!(!stats_result2.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &stats_result2.content[0] {
        let stats: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            stats.get("document_count").and_then(|v| v.as_u64()),
            Some(1)
        );
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_bm25_search_tool() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let dir = tempdir().expect("failed to create temp dir");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());
    let index_path = dir.path().to_string_lossy().to_string();

    // Index a document
    let index_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("doc_id".to_string(), json!("doc_rust")),
            ("doc_path".to_string(), json!("lib.rs")),
            (
                "content".to_string(),
                json!("Rust is a beautiful multi-paradigm systems programming language."),
            ),
            ("kind".to_string(), json!("code")),
        ]
        .into_iter()
        .collect(),
    );

    let index_result = server
        .call_tool("search_index", index_args)
        .await
        .expect("search_index should succeed");
    assert!(!index_result.is_error.unwrap_or(false));

    // Perform BM25 search
    let search_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("query".to_string(), json!("Rust programming")),
            ("limit".to_string(), json!(5)),
        ]
        .into_iter()
        .collect(),
    );

    let search_result = server
        .call_tool("bm25_search", search_args)
        .await
        .expect("bm25_search should succeed");

    assert!(!search_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &search_result.content[0] {
        let results: serde_json::Value = serde_json::from_str(text).unwrap();
        let arr = results.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].get("id").and_then(|v| v.as_str()), Some("doc_rust"));
        assert_eq!(arr[0].get("path").and_then(|v| v.as_str()), Some("lib.rs"));
        assert!(arr[0].get("score").and_then(|v| v.as_f64()).unwrap() > 0.0);
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_search_code_leading_dash_pattern_and_path_not_interpreted_as_flags() {
    if std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("Skipping live ripgrep integration assertions: `rg` is not installed in PATH");
        return;
    }

    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let workspace = tempdir().expect("failed to create workspace dir");
    std::fs::write(
        workspace.path().join("sample.txt"),
        "inert_rg_marker_value\nnormal_line\n",
    )
    .unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // 1. Leading-dash pattern `-i` with uppercase path must NOT be parsed as `rg -i INERT_RG_MARKER_VALUE`
    let args = Some(
        [
            ("pattern".to_string(), json!("-i")),
            ("path".to_string(), json!("INERT_RG_MARKER_VALUE")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should return tool result");

    if !result.is_error.unwrap_or(false) {
        if let ContentBlock::Text { text, .. } = &result.content[0] {
            let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
            let arr = parsed.as_array().unwrap();
            assert!(
                arr.is_empty(),
                "Expected no match on lowercase file when pattern is '-i', got: {}",
                text
            );
        } else {
            panic!("Expected text block");
        }
    }

    // 2. Leading-dash path must not be parsed as an rg flag
    let args = Some(
        [
            ("pattern".to_string(), json!("normal_line")),
            ("path".to_string(), json!("--files")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should return tool result");

    if !result.is_error.unwrap_or(false) {
        if let ContentBlock::Text { text, .. } = &result.content[0] {
            let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
            let arr = parsed.as_array().unwrap();
            assert!(
                arr.is_empty(),
                "Expected empty results for nonexistent '--files' path, got: {}",
                text
            );
        } else {
            panic!("Expected text block");
        }
    }

    // 3. Legitimate workspace-scoped search still finds matches (including with valid alphanumeric extensions)
    let args = Some(
        [
            ("pattern".to_string(), json!("normal_line")),
            ("path".to_string(), json!(".")),
            ("extensions".to_string(), json!("txt")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should succeed");
    assert!(!result.is_error.unwrap_or(true));
    if let ContentBlock::Text { text, .. } = &result.content[0] {
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1, "Expected 1 match, got: {}", text);
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_search_code_workspace_confinement_and_extension_validation() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let workspace = tempdir().expect("failed to create workspace dir");
    let outside = tempdir().expect("failed to create outside dir");
    let canary_file = outside.path().join("canary.txt");
    std::fs::write(&canary_file, "OUTSIDE_SEARCH_CANARY").unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // 1. Absolute path outside workspace rejected
    let args = Some(
        [
            ("pattern".to_string(), json!("OUTSIDE_SEARCH_CANARY")),
            (
                "path".to_string(),
                json!(outside.path().to_string_lossy().to_string()),
            ),
        ]
        .into_iter()
        .collect(),
    );
    let result = server.call_tool("search_code", args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected outside absolute path to be rejected"
    );

    // 2. Relative traversal outside workspace rejected
    let args = Some(
        [
            ("pattern".to_string(), json!("root")),
            ("path".to_string(), json!("../../etc")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server.call_tool("search_code", args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected relative traversal path to be rejected"
    );

    // 3. Symlink escaping workspace rejected
    #[cfg(unix)]
    {
        let link_path = workspace.path().join("outside_link");
        std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();

        let args = Some(
            [
                ("pattern".to_string(), json!("OUTSIDE_SEARCH_CANARY")),
                ("path".to_string(), json!("outside_link")),
            ]
            .into_iter()
            .collect(),
        );
        let result = server.call_tool("search_code", args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected symlink escaping workspace to be rejected"
        );
    }

    // 4. Non-alphanumeric extensions rejected
    for bad_ext in &["rs;sh", "*.rs", "--pre=sh", "rs/txt", "rs:*.py"] {
        let args = Some(
            [
                ("pattern".to_string(), json!("test")),
                ("path".to_string(), json!(".")),
                ("extensions".to_string(), json!(bad_ext)),
            ]
            .into_iter()
            .collect(),
        );
        let result = server.call_tool("search_code", args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected invalid extension '{}' to be rejected",
            bad_ext
        );
    }
}

#[tokio::test]
async fn test_concurrent_bm25_search_and_search_stats_no_lock_errors_or_writer_alloc() {
    use gestalt_core::ports::outbound::search::LocalSearchEngine;
    use gestalt_mcp::tools::SearchEngineRegistry;
    use gestalt_search::TantivySearchEngine;
    use std::sync::Arc;

    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempdir().expect("failed to create temp dir");
    let index_dir = dir.path().join("concurrent_index");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());

    // Seed one document on disk and drop the seeding engine so the server starts cold.
    {
        let seeder = TantivySearchEngine::new(&index_dir, 1).expect("seed engine should open");
        seeder
            .index_document(
                "seed_1",
                "src/search.rs",
                "Tantivy concurrent reader benchmark document",
                "code",
            )
            .await
            .expect("seed index_document should succeed");
    }

    let registry = Arc::new(SearchEngineRegistry::default());
    let server = Arc::new(McpServer::new(
        "test-concurrent-search".into(),
        "1.0.0".into(),
    ));
    tools::register_standard_tools_with_search_registry(&server, Arc::clone(&registry))
        .await
        .expect("standard tools should register");

    let index_path = index_dir.to_string_lossy().to_string();
    let mut join_set = tokio::task::JoinSet::new();

    for i in 0..20 {
        let srv = Arc::clone(&server);
        let path = index_path.clone();
        join_set.spawn(async move {
            if i % 2 == 0 {
                let args = Some(
                    [
                        ("index_path".to_string(), json!(path)),
                        ("query".to_string(), json!("Tantivy concurrent")),
                        ("limit".to_string(), json!(5)),
                    ]
                    .into_iter()
                    .collect(),
                );
                let res = srv
                    .call_tool("bm25_search", args)
                    .await
                    .expect("bm25_search call should not fail");
                assert!(
                    !res.is_error.unwrap_or(false),
                    "bm25_search returned error: {:?}",
                    res.content
                );
                if let ContentBlock::Text { text, .. } = &res.content[0] {
                    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
                    assert_eq!(parsed.as_array().unwrap().len(), 1);
                } else {
                    panic!("Expected text block");
                }
            } else {
                let args = Some(
                    [("index_path".to_string(), json!(path))]
                        .into_iter()
                        .collect(),
                );
                let res = srv
                    .call_tool("search_stats", args)
                    .await
                    .expect("search_stats call should not fail");
                assert!(
                    !res.is_error.unwrap_or(false),
                    "search_stats returned error: {:?}",
                    res.content
                );
                if let ContentBlock::Text { text, .. } = &res.content[0] {
                    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
                    assert_eq!(
                        parsed.get("document_count").and_then(|v| v.as_u64()),
                        Some(1)
                    );
                } else {
                    panic!("Expected text block");
                }
            }
        });
    }

    while let Some(outcome) = join_set.join_next().await {
        outcome.expect("concurrent search task panicked");
    }

    assert_eq!(
        registry.len(),
        1,
        "all concurrent reads should share one cached engine"
    );
    let cached = registry
        .get_cached(&index_dir)
        .expect("engine should be cached");
    assert!(
        !cached.has_writer(),
        "read-only concurrent bm25_search and search_stats must allocate zero IndexWriters"
    );
}

#[tokio::test]
async fn test_search_engine_lifecycle_reuses_cache_and_allows_second_readonly_engine() {
    use gestalt_core::ports::outbound::search::LocalSearchEngine;
    use gestalt_mcp::tools::SearchEngineRegistry;
    use gestalt_search::TantivySearchEngine;
    use std::sync::Arc;

    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempdir().expect("failed to create temp dir");
    let index_dir = dir.path().join("lifecycle_index");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());

    let registry = Arc::new(SearchEngineRegistry::default());
    let server = McpServer::new("test-lifecycle-search".into(), "1.0.0".into());
    tools::register_standard_tools_with_search_registry(&server, Arc::clone(&registry))
        .await
        .expect("standard tools should register");

    let index_path = index_dir.to_string_lossy().to_string();
    let stats_args = Some(
        [("index_path".to_string(), json!(index_path))]
            .into_iter()
            .collect(),
    );

    // First read call opens and caches the engine without allocating a writer.
    let res1 = server
        .call_tool("search_stats", stats_args.clone())
        .await
        .expect("search_stats should succeed");
    assert!(!res1.is_error.unwrap_or(false));
    let engine_first = registry
        .get_cached(&index_dir)
        .expect("engine should be cached after first call");
    assert!(!engine_first.has_writer());

    // Subsequent calls (including relative path alias) reuse the exact same Arc.
    let relative_args = Some(
        [
            ("index_path".to_string(), json!("lifecycle_index")),
            ("query".to_string(), json!("anything")),
        ]
        .into_iter()
        .collect(),
    );
    let res2 = server
        .call_tool("bm25_search", relative_args)
        .await
        .expect("bm25_search should succeed");
    assert!(!res2.is_error.unwrap_or(false));

    let engine_second = registry
        .get_cached(&index_dir)
        .expect("engine should still be cached");
    assert!(
        Arc::ptr_eq(&engine_first, &engine_second),
        "repeated calls on the same index_path must reuse one cached engine"
    );
    assert_eq!(registry.len(), 1);

    // While reads are active on the cached engine, a second read-only engine can open the same directory.
    let external_readonly =
        TantivySearchEngine::new(&index_dir, 1).expect("second read-only engine should open");
    assert!(!external_readonly.has_writer());
    let (ext_count, cached_res) = tokio::join!(
        external_readonly.doc_count(),
        server.call_tool("search_stats", stats_args.clone())
    );
    assert_eq!(ext_count.expect("external doc_count should succeed"), 0);
    assert!(!cached_res
        .expect("cached search_stats should succeed")
        .is_error
        .unwrap_or(false));
    assert!(!engine_first.has_writer());
    drop(external_readonly);

    // First write lazily initializes the writer and makes the document immediately visible.
    let index_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("doc_id".to_string(), json!("doc_life")),
            ("doc_path".to_string(), json!("notes.md")),
            (
                "content".to_string(),
                json!("Lifecycle immediate visibility test"),
            ),
            ("kind".to_string(), json!("note")),
        ]
        .into_iter()
        .collect(),
    );
    let idx_res = server
        .call_tool("search_index", index_args)
        .await
        .expect("search_index should succeed");
    assert!(!idx_res.is_error.unwrap_or(false));
    assert!(engine_first.has_writer());

    let stats_after = server
        .call_tool("search_stats", stats_args)
        .await
        .expect("search_stats should succeed");
    if let ContentBlock::Text { text, .. } = &stats_after.content[0] {
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed.get("document_count").and_then(|v| v.as_u64()),
            Some(1)
        );
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_benchmark_100_repeated_search_calls_cached_vs_uncached() {
    use gestalt_core::ports::outbound::search::LocalSearchEngine;
    use gestalt_search::TantivySearchEngine;
    use std::time::Instant;

    fn percentile_us(samples: &mut [u128], pct: usize) -> u128 {
        samples.sort_unstable();
        let idx = ((samples.len() - 1) * pct) / 100;
        samples[idx]
    }

    const ITERATIONS: usize = 100;

    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempdir().expect("failed to create temp dir");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());

    let read_index_dir = dir.path().join("bench_reads");
    let write_uncached_dir = dir.path().join("bench_write_uncached");
    let write_cached_dir = dir.path().join("bench_write_cached");

    // Seed read index with 10 documents.
    {
        let seeder = TantivySearchEngine::new(&read_index_dir, 1).unwrap();
        for i in 0..10 {
            seeder
                .index_document(
                    &format!("doc_{}", i),
                    &format!("src/file_{}.rs", i),
                    &format!("Rust Tantivy BM25 benchmark document number {}", i),
                    "code",
                )
                .await
                .unwrap();
        }
    }

    let server = test_server().await;
    let read_path_str = read_index_dir.to_string_lossy().to_string();
    let write_cached_path_str = write_cached_dir.to_string_lossy().to_string();

    // --- 1. bm25_search: uncached (per-call reopen) vs cached (MCP registry) ---
    let mut uncached_search_us = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        let engine = TantivySearchEngine::new(&read_index_dir, 1).unwrap();
        let hits = engine.search("Tantivy benchmark", 5).await.unwrap();
        assert!(!hits.is_empty());
        uncached_search_us.push(start.elapsed().as_micros());
    }

    let search_args = Some(
        [
            ("index_path".to_string(), json!(read_path_str)),
            ("query".to_string(), json!("Tantivy benchmark")),
            ("limit".to_string(), json!(5)),
        ]
        .into_iter()
        .collect(),
    );
    // Warm the cache with 1 call before measuring steady-state repeated calls
    let _ = server
        .call_tool("bm25_search", search_args.clone())
        .await
        .unwrap();
    let mut cached_search_us = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        let res = server
            .call_tool("bm25_search", search_args.clone())
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(false));
        cached_search_us.push(start.elapsed().as_micros());
    }

    // --- 2. search_stats: uncached (per-call reopen) vs cached (MCP registry) ---
    let mut uncached_stats_us = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        let engine = TantivySearchEngine::new(&read_index_dir, 1).unwrap();
        let count = engine.doc_count().await.unwrap();
        assert_eq!(count, 10);
        uncached_stats_us.push(start.elapsed().as_micros());
    }

    let stats_args = Some(
        [("index_path".to_string(), json!(read_path_str))]
            .into_iter()
            .collect(),
    );
    let mut cached_stats_us = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        let res = server
            .call_tool("search_stats", stats_args.clone())
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(false));
        cached_stats_us.push(start.elapsed().as_micros());
    }

    // --- 3. search_index: uncached (per-call reopen + writer alloc) vs cached ---
    let mut uncached_index_us = Vec::with_capacity(ITERATIONS);
    for i in 0..ITERATIONS {
        let start = Instant::now();
        let engine = TantivySearchEngine::new(&write_uncached_dir, 1).unwrap();
        engine
            .index_document(
                &format!("u_{}", i),
                "bench.rs",
                "benchmark uncached write payload",
                "code",
            )
            .await
            .unwrap();
        uncached_index_us.push(start.elapsed().as_micros());
    }

    let mut cached_index_us = Vec::with_capacity(ITERATIONS);
    for i in 0..ITERATIONS {
        let args = Some(
            [
                ("index_path".to_string(), json!(write_cached_path_str)),
                ("doc_id".to_string(), json!(format!("c_{}", i))),
                ("doc_path".to_string(), json!("bench.rs")),
                (
                    "content".to_string(),
                    json!("benchmark cached write payload"),
                ),
                ("kind".to_string(), json!("code")),
            ]
            .into_iter()
            .collect(),
        );
        let start = Instant::now();
        let res = server.call_tool("search_index", args).await.unwrap();
        assert!(!res.is_error.unwrap_or(false));
        cached_index_us.push(start.elapsed().as_micros());
    }

    let u_search_p50 = percentile_us(&mut uncached_search_us, 50);
    let u_search_p95 = percentile_us(&mut uncached_search_us, 95);
    let c_search_p50 = percentile_us(&mut cached_search_us, 50);
    let c_search_p95 = percentile_us(&mut cached_search_us, 95);

    let u_stats_p50 = percentile_us(&mut uncached_stats_us, 50);
    let u_stats_p95 = percentile_us(&mut uncached_stats_us, 95);
    let c_stats_p50 = percentile_us(&mut cached_stats_us, 50);
    let c_stats_p95 = percentile_us(&mut cached_stats_us, 95);

    let u_index_p50 = percentile_us(&mut uncached_index_us, 50);
    let u_index_p95 = percentile_us(&mut uncached_index_us, 95);
    let c_index_p50 = percentile_us(&mut cached_index_us, 50);
    let c_index_p95 = percentile_us(&mut cached_index_us, 95);

    eprintln!(
        "Benchmark (100 iterations):\n\
         - bm25_search:  uncached p50={}us p95={}us | cached p50={}us p95={}us\n\
         - search_stats: uncached p50={}us p95={}us | cached p50={}us p95={}us\n\
         - search_index: uncached p50={}us p95={}us | cached p50={}us p95={}us",
        u_search_p50,
        u_search_p95,
        c_search_p50,
        c_search_p95,
        u_stats_p50,
        u_stats_p95,
        c_stats_p50,
        c_stats_p95,
        u_index_p50,
        u_index_p95,
        c_index_p50,
        c_index_p95,
    );

    assert!(
        c_search_p50 < u_search_p50,
        "expected cached bm25_search median ({c_search_p50}us) < uncached ({u_search_p50}us)"
    );
    assert!(
        c_stats_p50 < u_stats_p50,
        "expected cached search_stats median ({c_stats_p50}us) < uncached ({u_stats_p50}us)"
    );
    assert!(
        c_index_p50 < u_index_p50,
        "expected cached search_index median ({c_index_p50}us) < uncached ({u_index_p50}us)"
    );
}
