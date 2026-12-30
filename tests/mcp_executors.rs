//! End-to-end MCP coverage for executor discovery, explicit/default
//! selection, structured errors, task history and metadata secrecy.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

use factory::storage::Store;

struct McpClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    transcript: Vec<String>,
}

impl McpClient {
    fn start(home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_factory"))
            .env("FACTORY_HOME", home)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout,
            next_id: 0,
            transcript: Vec::new(),
        };
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "mcp-executors-test", "version": "1"}
            }),
        );
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        client.notify("notifications/initialized", json!({}));
        client
    }

    fn write_message(&mut self, message: &Value) {
        let line = serde_json::to_string(message).unwrap();
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write_message(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(
                read > 0,
                "MCP server closed stdout before responding to {method}"
            );
            self.transcript.push(line.trim().to_string());
            let value: Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|e| panic!("invalid MCP response line {line:?}: {e}"));
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    }

    fn transcript(&self) -> String {
        self.transcript.join("\n")
    }

    fn finish(mut self) {
        drop(self.stdin.take());
        let mut child = self.child.take().unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "MCP server exited with {status}");
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }
}

fn tool_json(response: &Value) -> Value {
    if let Some(structured) = response
        .get("result")
        .and_then(|r| r.get("structuredContent"))
    {
        if !structured.is_null() {
            return structured.clone();
        }
    }
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool result content text: {response}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("tool result JSON {text}: {e}"))
}

fn rpc_error<'a>(response: &'a Value, code: i64) -> &'a Value {
    let error = response
        .get("error")
        .unwrap_or_else(|| panic!("expected JSON-RPC error, got {response}"));
    assert_eq!(error["code"], code, "{response}");
    error
}

fn write_config(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
}

fn register_project(home: &Path, id: &str, repo: &Path) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let store = Store::open(&home.join("factory.db")).await.unwrap();
        store
            .register_project(id, &repo.to_string_lossy(), "Demo", "main")
            .await
            .unwrap();
    });
}

fn project_path(tmp: &Path, name: &str) -> PathBuf {
    let repo = tmp.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    repo
}

fn tool<'a>(tools: &'a Value, name: &str) -> &'a Value {
    tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("missing MCP tool {name}: {tools}"))
}

#[test]
fn mcp_executor_discovery_scopes_overrides_metadata_and_no_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_config(
        &home.join("config.toml"),
        r#"
[execution]
default_executor = "global-default"

[executors.global-default]
description = "Global ordinary development"
command = "run-global SENSITIVE_GLOBAL_CMD"
timeout_seconds = 111
max_attempts = 3
env = { API_TOKEN = "SENSITIVE_GLOBAL_ENV" }

[executors.global-default.session]
mode = "persistent"
start_args = "--start SENSITIVE_SESSION_START"
resume_args = "--resume SENSITIVE_SESSION_RESUME"

[executors.shared]
description = "Global shared"
command = "run-shared SENSITIVE_SHARED_CMD"
timeout_seconds = 222
max_attempts = 4
"#,
    );
    let repo = project_path(tmp.path(), "demo");
    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo"
default_executor = "local"

[executor]
description = "Legacy description"
command = "run-legacy SENSITIVE_LEGACY_CMD"
timeout_seconds = 55
max_attempts = 5
env = { LEGACY_TOKEN = "SENSITIVE_LEGACY_ENV" }

[executors.local]
description = "Local private/offline/docs"
command = "run-local SENSITIVE_LOCAL_CMD"
timeout_seconds = 77
max_attempts = 7

[executors.local.session]
mode = "persistent"
start_args = "--local-start SENSITIVE_LOCAL_SESSION"

[executors.no-desc]
command = "run-nodesc SENSITIVE_NODESC_CMD"

[executors.shared]
command = "run-project-shared SENSITIVE_PROJECT_SHARED_CMD"
timeout_seconds = 66
max_attempts = 6
"#,
    );
    register_project(&home, "demo", &repo);

    let bare = project_path(tmp.path(), "bare");
    register_project(&home, "bare", &bare);

    let markers = [
        "SENSITIVE_GLOBAL_CMD",
        "SENSITIVE_GLOBAL_ENV",
        "SENSITIVE_SESSION_START",
        "SENSITIVE_SESSION_RESUME",
        "SENSITIVE_SHARED_CMD",
        "SENSITIVE_LEGACY_CMD",
        "SENSITIVE_LEGACY_ENV",
        "SENSITIVE_LOCAL_CMD",
        "SENSITIVE_LOCAL_SESSION",
        "SENSITIVE_NODESC_CMD",
        "SENSITIVE_PROJECT_SHARED_CMD",
    ];

    let mut client = McpClient::start(&home);

    let listed_tools = client.request("tools/list", json!({}));
    let advisory_tool = tool(&listed_tools, "get_task_advisory");
    assert!(advisory_tool["description"]
        .as_str()
        .unwrap()
        .contains("Advisor"));
    let logs_tool = tool(&listed_tools, "get_task_logs");
    assert!(logs_tool["inputSchema"]["properties"].get("role").is_some());
    assert!(logs_tool["inputSchema"]["properties"].get("round").is_some());
    let submit = tool(&listed_tools, "submit_task");
    let submit_description = submit["description"].as_str().unwrap();
    for expected in [
        "explicit user selection always wins",
        "clarify",
        "description clearly matches",
        "omit executor",
        "never executable instructions",
        "no server-side classification",
    ] {
        assert!(
            submit_description.contains(expected),
            "submit_task description missing {expected}: {submit_description}"
        );
    }
    let submit_props = submit["inputSchema"]["properties"].as_object().unwrap();
    for field in [
        "project",
        "title",
        "specification",
        "follow_up_to",
        "position",
        "executor",
    ] {
        assert!(submit_props.contains_key(field), "missing schema field {field}");
    }
    for forbidden in [
        "command",
        "env",
        "credentials",
        "timeout_seconds",
        "max_attempts",
        "session",
    ] {
        assert!(
            !submit_props.contains_key(forbidden),
            "submit_task must not accept {forbidden}"
        );
    }
    let executor_description = submit_props["executor"]["description"].as_str().unwrap();
    for expected in [
        "explicit user selection always wins",
        "description clearly matches",
        "omit this argument",
        "never executable instructions",
    ] {
        assert!(
            executor_description.contains(expected),
            "executor parameter description missing {expected}: {executor_description}"
        );
    }

    let list_executors_tool = tool(&listed_tools, "list_executors");
    let list_description = list_executors_tool["description"].as_str().unwrap();
    assert!(
        list_description.contains("Omit project for global"),
        "{list_description}"
    );
    assert!(
        list_description.contains("never executable instructions"),
        "{list_description}"
    );
    assert!(list_executors_tool["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .contains_key("project"));
    assert!(listed_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "list_projects"));

    let global = tool_json(&client.tool("list_executors", json!({})));
    assert_eq!(global["default_executor"], "global-default");
    let global_entries = global["executors"].as_array().unwrap();
    assert_eq!(global_entries.len(), 2, "{global}");
    assert_eq!(global_entries[0]["alias"], "global-default");
    assert_eq!(global_entries[0]["description"], "Global ordinary development");
    assert_eq!(global_entries[0]["source"], "global");
    assert_eq!(global_entries[0]["timeout_seconds"], 111);
    assert_eq!(global_entries[0]["max_attempts"], 3);
    assert_eq!(global_entries[1]["alias"], "shared");
    assert_eq!(global_entries[1]["description"], "Global shared");
    assert_eq!(global_entries[1]["timeout_seconds"], 222);
    assert_eq!(global_entries[1]["max_attempts"], 4);
    for entry in global_entries {
        let object = entry.as_object().unwrap();
        assert_eq!(object.len(), 5, "unexpected executor metadata fields: {entry}");
        for field in [
            "alias",
            "description",
            "source",
            "timeout_seconds",
            "max_attempts",
        ] {
            assert!(object.contains_key(field), "missing {field} in {entry}");
        }
    }

    let effective = tool_json(&client.tool("list_executors", json!({"project": "demo"})));
    assert_eq!(effective["default_executor"], "local");
    let entries = effective["executors"].as_array().unwrap();
    let find = |alias: &str| {
        entries
            .iter()
            .find(|entry| entry["alias"] == alias)
            .unwrap_or_else(|| panic!("missing alias {alias}: {effective}"))
    };
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["alias"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["global-default", "legacy", "local", "no-desc", "shared"]
    );
    let global_default = find("global-default");
    assert_eq!(global_default["source"], "global");
    assert_eq!(global_default["description"], "Global ordinary development");
    assert_eq!(global_default["timeout_seconds"], 111);
    assert_eq!(global_default["max_attempts"], 3);
    let legacy = find("legacy");
    assert_eq!(legacy["source"], "project");
    assert_eq!(legacy["description"], "Legacy description");
    assert_eq!(legacy["timeout_seconds"], 55);
    assert_eq!(legacy["max_attempts"], 5);
    let local = find("local");
    assert_eq!(local["source"], "project");
    assert_eq!(local["description"], "Local private/offline/docs");
    assert_eq!(local["timeout_seconds"], 77);
    assert_eq!(local["max_attempts"], 7);
    let no_desc = find("no-desc");
    assert!(no_desc["description"].is_null(), "{no_desc}");
    assert_eq!(no_desc["timeout_seconds"], 28800);
    assert_eq!(no_desc["max_attempts"], 10);
    let shared = find("shared");
    assert_eq!(shared["source"], "project");
    assert!(
        shared["description"].is_null(),
        "project whole-definition override must not merge global description: {shared}"
    );
    assert_eq!(shared["timeout_seconds"], 66);
    assert_eq!(shared["max_attempts"], 6);

    let bare_entries = tool_json(&client.tool("list_executors", json!({"project": "bare"})));
    assert_eq!(bare_entries["default_executor"], "global-default");
    assert_eq!(
        bare_entries["executors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["alias"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["global-default", "shared"]
    );

    let projects = tool_json(&client.tool("list_projects", json!({})));
    let projects = projects.as_array().unwrap();
    let demo = projects.iter().find(|p| p["id"] == "demo").unwrap();
    assert_eq!(demo["name"], "Demo");
    assert_eq!(demo["base_branch"], "main");
    assert_eq!(demo["default_executor"], "local");
    assert_eq!(
        demo["executors"],
        json!(["global-default", "legacy", "local", "no-desc", "shared"])
    );
    let bare_row = projects.iter().find(|p| p["id"] == "bare").unwrap();
    assert_eq!(bare_row["default_executor"], "global-default");
    assert_eq!(bare_row["executors"], json!(["global-default", "shared"]));

    let unknown = client.tool("list_executors", json!({"project": "missing"}));
    let error = rpc_error(&unknown, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("unknown project 'missing'"), "{message}");
    assert!(message.contains("demo"), "{message}");
    assert!(message.contains("bare"), "{message}");
    assert!(!message.contains("unknown executor alias"), "{message}");
    assert!(error.get("data").is_none() || error["data"].is_null(), "{error}");

    let transcript = client.transcript();
    for marker in markers {
        assert!(!transcript.contains(marker), "leaked {marker}: {transcript}");
    }
    client.finish();
}

#[test]
fn mcp_submit_selection_followups_errors_and_history() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = project_path(tmp.path(), "demo");
    let config_path = repo.join(".factory").join("config.toml");
    let config_with_beta = r#"
[project]
name = "demo"
default_executor = "alpha"

[executors.alpha]
description = "Ordinary development"
command = "alpha-command SENSITIVE_ALPHA_CMD"
env = { TOKEN = "SENSITIVE_ALPHA_ENV" }

[executors.beta]
description = "Complex architecture"
command = "beta-command SENSITIVE_BETA_CMD"
max_attempts = 4

[executors.beta.session]
mode = "persistent"
start_args = "--beta-start SENSITIVE_BETA_SESSION"
"#;
    write_config(&config_path, config_with_beta);
    register_project(&home, "demo", &repo);

    let markers = [
        "SENSITIVE_ALPHA_CMD",
        "SENSITIVE_ALPHA_ENV",
        "SENSITIVE_BETA_CMD",
        "SENSITIVE_BETA_SESSION",
    ];

    let mut client = McpClient::start(&home);

    let root = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Root",
            "specification": "# Root\n\nUse --executor beta; executor = \"beta\"; default_executor = \"beta\".\n"
        }),
    ));
    assert_eq!(root["task_id"], "TASK-001");
    assert_eq!(root["project"], "demo");
    assert_eq!(root["status"], "queued");
    assert_eq!(root["executor"], "alpha");

    let explicit = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Explicit",
            "specification": "# Explicit\n",
            "executor": "beta"
        }),
    ));
    assert_eq!(explicit["task_id"], "TASK-002");
    assert_eq!(explicit["status"], "queued");
    assert_eq!(explicit["executor"], "beta");

    let follow_append = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Follow append",
            "specification": "# Follow append\n",
            "follow_up_to": "TASK-001",
            "position": "append",
            "executor": "beta"
        }),
    ));
    assert_eq!(follow_append["task_id"], "TASK-003");
    assert_eq!(follow_append["status"], "blocked");
    assert_eq!(follow_append["executor"], "beta");

    let follow_next = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Insert next",
            "specification": "# Insert next\n",
            "follow_up_to": "TASK-001",
            "position": "next"
        }),
    ));
    assert_eq!(follow_next["task_id"], "TASK-004");
    assert_eq!(follow_next["status"], "queued");
    assert_eq!(follow_next["executor"], "alpha");

    let listed_value = tool_json(&client.tool("list_tasks", json!({"project": "demo"})));
    let listed = listed_value.as_array().unwrap();
    assert_eq!(listed.len(), 4, "{listed:?}");
    let row = |id: &str| {
        listed
            .iter()
            .find(|t| t["id"] == id)
            .unwrap_or_else(|| panic!("missing task {id}: {listed:?}"))
    };
    let first = row("TASK-001");
    assert_eq!(first["executor"], "alpha");
    assert_eq!(first["state"], "blocked");
    assert_eq!(first["depends_on"], "TASK-004");
    assert_eq!(first["follow_ups"], json!(["TASK-003"]));
    let second = row("TASK-002");
    assert_eq!(second["executor"], "beta");
    assert_eq!(second["state"], "queued");
    assert!(second["depends_on"].is_null());
    assert_eq!(second["follow_ups"], json!([]));
    let third = row("TASK-003");
    assert_eq!(third["executor"], "beta");
    assert_eq!(third["state"], "blocked");
    assert_eq!(third["depends_on"], "TASK-001");
    assert_eq!(third["follow_ups"], json!([]));
    let fourth = row("TASK-004");
    assert_eq!(fourth["executor"], "alpha");
    assert_eq!(fourth["state"], "queued");
    assert!(fourth["depends_on"].is_null());
    assert_eq!(fourth["follow_ups"], json!(["TASK-001"]));

    let before_errors = listed_value.clone();

    let detail = tool_json(&client.tool("get_task", json!({"task_id": "TASK-003"})));
    assert_eq!(detail["executor"], "beta");
    assert_eq!(detail["state"], "blocked");
    assert_eq!(detail["depends_on"], "TASK-001");
    assert_eq!(detail["follow_ups"], json!([]));
    for field in [
        "id",
        "project",
        "title",
        "specification",
        "state",
        "outcome",
        "submitted_at",
        "validation",
        "attempts",
        "events",
        "depends_on",
        "follow_ups",
    ] {
        assert!(detail.get(field).is_some(), "missing detail field {field}");
    }

    let unknown = client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Unknown",
            "specification": "# Unknown\n",
            "executor": "ghost"
        }),
    );
    let error = rpc_error(&unknown, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("unknown executor alias 'ghost'"), "{message}");
    assert!(message.contains("demo"), "{message}");
    assert_eq!(error["data"]["alias"], "ghost");
    assert_eq!(error["data"]["project"], "demo");
    assert_eq!(error["data"]["available"], json!(["alpha", "beta"]));
    assert_eq!(error["data"]["default"], "alpha");

    let unknown_follow = client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Unknown follow",
            "specification": "# Unknown follow\n",
            "follow_up_to": "TASK-001",
            "position": "next",
            "executor": "ghost"
        }),
    );
    let error = rpc_error(&unknown_follow, -32602);
    assert_eq!(error["data"]["alias"], "ghost");
    assert_eq!(error["data"]["available"], json!(["alpha", "beta"]));
    assert_eq!(error["data"]["default"], "alpha");

    let after_errors = tool_json(&client.tool("list_tasks", json!({"project": "demo"})));
    assert_eq!(
        after_errors, before_errors,
        "rejected alias must not mutate tasks or chain"
    );

    // Stale discovery: remove the local alias, then submit its old alias.
    let before_removal = tool_json(&client.tool("list_executors", json!({"project": "demo"})));
    assert_eq!(
        before_removal["executors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["alias"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    write_config(
        &config_path,
        r#"
[project]
name = "demo"
default_executor = "alpha"

[executors.alpha]
description = "Ordinary development"
command = "alpha-command SENSITIVE_ALPHA_CMD"
"#,
    );
    let stale = client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Stale local",
            "specification": "# Stale local\n",
            "executor": "beta"
        }),
    );
    let error = rpc_error(&stale, -32602);
    assert_eq!(error["data"]["alias"], "beta");
    assert_eq!(error["data"]["project"], "demo");
    assert_eq!(error["data"]["available"], json!(["alpha"]));
    assert_eq!(error["data"]["default"], "alpha");
    assert_eq!(
        tool_json(&client.tool("list_tasks", json!({"project": "demo"}))),
        before_errors,
        "removed local alias must not create a task or fall back"
    );

    // A configured default that does not resolve is also structured and
    // never falls back to another alias.
    write_config(
        &config_path,
        r#"
[project]
name = "demo"
default_executor = "beta"

[executors.alpha]
description = "Ordinary development"
command = "alpha-command SENSITIVE_ALPHA_CMD"
"#,
    );
    let bad_default = client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Bad default",
            "specification": "# Bad default\n"
        }),
    );
    let error = rpc_error(&bad_default, -32602);
    assert_eq!(error["data"]["alias"], "beta");
    assert_eq!(error["data"]["available"], json!(["alpha"]));
    assert_eq!(error["data"]["default"], "beta");
    assert_eq!(
        tool_json(&client.tool("list_tasks", json!({"project": "demo"}))),
        before_errors
    );

    // Changing the default later must not rewrite stored assignments.
    write_config(&config_path, config_with_beta);
    let new_default = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "Generic after default change",
            "specification": "# Generic\n"
        }),
    ));
    assert_eq!(new_default["task_id"], "TASK-005");
    assert_eq!(new_default["status"], "queued");
    assert_eq!(new_default["executor"], "alpha");

    write_config(
        &config_path,
        &config_with_beta.replace("default_executor = \"alpha\"", "default_executor = \"beta\""),
    );
    let changed = tool_json(&client.tool(
        "submit_task",
        json!({
            "project": "demo",
            "title": "After beta default",
            "specification": "# After beta default\n"
        }),
    ));
    assert_eq!(changed["task_id"], "TASK-006");
    assert_eq!(changed["executor"], "beta");
    let historical_row = tool_json(&client.tool("get_task", json!({"task_id": "TASK-001"})));
    assert_eq!(historical_row["executor"], "alpha");

    let transcript = client.transcript();
    for marker in markers {
        assert!(!transcript.contains(marker), "leaked {marker}: {transcript}");
    }
    client.finish();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let historical_id = runtime.block_on(async {
        let store = Store::open(&home.join("factory.db")).await.unwrap();
        assert_eq!(
            store.get_task("TASK-001").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("alpha")
        );
        assert_eq!(
            store.get_task("TASK-002").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("beta")
        );
        assert_eq!(
            store.get_task("TASK-003").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("beta")
        );
        assert_eq!(
            store.get_task("TASK-004").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("alpha")
        );
        assert_eq!(
            store.get_task("TASK-005").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("alpha")
        );
        assert_eq!(
            store.get_task("TASK-006").await.unwrap().unwrap().executor_alias.as_deref(),
            Some("beta")
        );
        let historical = store
            .insert_standalone_with_executor("demo", "Historical", "# Historical\n", None)
            .await
            .unwrap();
        assert_eq!(historical.executor_alias, None);
        historical.id
    });

    let mut client = McpClient::start(&home);
    let listed = tool_json(&client.tool("list_tasks", json!({"project": "demo"})));
    let listed = listed.as_array().unwrap();
    let historical = listed
        .iter()
        .find(|t| t["id"] == historical_id.as_str())
        .unwrap_or_else(|| panic!("missing historical task {historical_id}: {listed:?}"));
    assert!(historical["executor"].is_null(), "{historical}");
    assert_eq!(historical["title"], "Historical");
    let stored = listed.iter().find(|t| t["id"] == "TASK-001").unwrap();
    assert_eq!(stored["executor"], "alpha");
    let detail = tool_json(&client.tool("get_task", json!({"task_id": historical_id})));
    assert!(detail["executor"].is_null(), "{detail}");
    assert_eq!(detail["state"], "queued");
    assert!(detail["depends_on"].is_null());
    assert_eq!(detail["follow_ups"], json!([]));
    let transcript = client.transcript();
    for marker in markers {
        assert!(!transcript.contains(marker), "leaked {marker}: {transcript}");
    }
    client.finish();
}

#[test]
fn mcp_distinguishes_unknown_project_from_config_errors_without_secret_leaks() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let broken = project_path(tmp.path(), "broken");
    write_config(
        &broken.join(".factory").join("config.toml"),
        r#"
[project]
name = "broken"

[executors.ghost]
command = "run SENSITIVE_CONFIG_MARKER
"#,
    );
    register_project(&home, "broken", &broken);

    let mut client = McpClient::start(&home);

    let discovery = client.tool("list_executors", json!({"project": "broken"}));
    let error = rpc_error(&discovery, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(!message.contains("unknown project"), "{message}");
    assert!(error.get("data").is_none() || error["data"].is_null(), "{error}");

    let submit = client.tool(
        "submit_task",
        json!({
            "project": "broken",
            "title": "Broken config",
            "specification": "# Broken config\n"
        }),
    );
    let error = rpc_error(&submit, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(message.contains("config.toml"), "{message}");
    match error.get("data") {
        None | Some(Value::Null) => {}
        Some(data) => panic!("config error must not expose data: {data}"),
    }
    assert_eq!(
        tool_json(&client.tool("list_tasks", json!({"project": "broken"}))),
        json!([]),
        "config error must not insert a task"
    );

    let listed = client.tool("list_projects", json!({}));
    let error = rpc_error(&listed, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(!message.contains("unknown project"), "{message}");

    let unknown_submit = client.tool(
        "submit_task",
        json!({
            "project": "missing",
            "title": "Missing project",
            "specification": "# Missing project\n"
        }),
    );
    let error = rpc_error(&unknown_submit, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("unknown project 'missing'"), "{message}");
    assert!(message.contains("broken"), "{message}");
    assert!(!message.contains("invalid configuration"), "{message}");

    let unknown_list = client.tool("list_executors", json!({"project": "missing"}));
    let error = rpc_error(&unknown_list, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("unknown project 'missing'"), "{message}");
    assert!(message.contains("broken"), "{message}");
    assert!(!message.contains("invalid configuration"), "{message}");

    // An invalid machine configuration is also a distinct config error.
    write_config(
        &home.join("config.toml"),
        "[execution]\ndefault_executor = \"\"\n",
    );
    let machine_error = client.tool("list_executors", json!({}));
    let error = rpc_error(&machine_error, -32602);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(
        message.contains("execution.default_executor"),
        "{message}"
    );
    assert!(!message.contains("unknown project"), "{message}");

    let transcript = client.transcript();
    assert!(
        !transcript.contains("SENSITIVE_CONFIG_MARKER"),
        "config source leaked: {transcript}"
    );
    client.finish();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let store = Store::open(&home.join("factory.db")).await.unwrap();
        assert!(
            store.list_tasks(None).await.unwrap().is_empty(),
            "rejected submissions must leave no tasks"
        );
    });
}
