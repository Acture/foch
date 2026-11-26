//! The project manifest in the editor: the problems the server reports for
//! it, over the real protocol.
//!
//! The server is the production binary, driven over stdio as the editor
//! drives it. Nothing here reads the server's internals: the manifest is
//! opened, and the diagnostics that come back are what the editor shows.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tower_lsp::lsp_types::Url;

const MANIFEST: &str = "[gui]\ncolour = \"blue\"\n";

#[test]
fn a_manifest_reports_its_unknown_fields_over_the_protocol() {
	let scratch = TempDir::new().expect("LSP test scratch");
	let manifest = scratch.path().join("foch.toml");
	fs::write(&manifest, MANIFEST).expect("write manifest");
	let mut server = StdioLsp::start(scratch.path());
	server.initialize();
	let uri = Url::from_file_path(&manifest).expect("manifest uri");
	server.open(&uri, MANIFEST);
	let diagnostics = server.wait_for_diagnostics(&uri);
	assert_eq!(
		diagnostics.len(),
		1,
		"one diagnostic for the unknown field: {diagnostics:?}"
	);
	let diagnostic = &diagnostics[0];
	assert_eq!(diagnostic["severity"], json!(1), "an error: {diagnostic:?}");
	assert_eq!(diagnostic["source"], json!("foch"));
	assert!(
		diagnostic["message"]
			.as_str()
			.is_some_and(|message| message.contains("unknown field `colour`")),
		"{diagnostic:?}"
	);
	// The diagnostic points at the field, not at the whole file.
	assert_eq!(diagnostic["range"]["start"]["line"], json!(1));
	assert_eq!(diagnostic["range"]["start"]["character"], json!(0));
	assert_eq!(diagnostic["range"]["end"]["character"], json!(6));
}

#[test]
fn a_manifest_reports_its_visibility_override_doubts_over_the_protocol() {
	let scratch = TempDir::new().expect("LSP test scratch");
	let manifest = scratch.path().join("foch.toml");
	// The rebound form: in the button's own context `ROOT` is the clicked
	// province, not the country the decision runs for.
	let text = "[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"controller = { alliance_with = ROOT }\"\n";
	fs::write(&manifest, text).expect("write manifest");
	let mut server = StdioLsp::start(scratch.path());
	server.initialize();
	let uri = Url::from_file_path(&manifest).expect("manifest uri");
	server.open(&uri, text);
	let diagnostics = server.wait_for_diagnostics(&uri);
	assert_eq!(
		diagnostics.len(),
		1,
		"one warning about the trigger: {diagnostics:?}"
	);
	let diagnostic = &diagnostics[0];
	assert_eq!(
		diagnostic["severity"],
		json!(2),
		"a warning: {diagnostic:?}"
	);
	assert!(
		diagnostic["message"]
			.as_str()
			.is_some_and(|message| message.contains("`FROM`")),
		"{diagnostic:?}"
	);
	// The warning sits on the trigger it doubts.
	assert_eq!(diagnostic["range"]["start"]["line"], json!(3));
}

/// The manifest of a playset whose mod keeps a button in its GUI.
const PROJECT_MANIFEST: &str = r#"[project]
game = "eu4"
game_path = "game-root"

[[project.mods]]
id = "my_mod"
path = "my_mod"
"#;

const CUSTOM_GUI: &str = r#"
custom_button = {
	name = "my_button"
	potential = { always = yes }
}
"#;

#[test]
fn a_visibility_override_is_named_with_the_button_the_migration_keeps() {
	let scratch = TempDir::new().expect("LSP test scratch");
	let manifest = scratch.path().join("foch.toml");
	fs::write(&manifest, PROJECT_MANIFEST).expect("write project manifest");
	fs::create_dir_all(scratch.path().join("game-root")).expect("game root");
	let mod_root = scratch.path().join("my_mod");
	fs::create_dir_all(mod_root.join("common/custom_gui")).expect("custom gui directory");
	fs::write(mod_root.join("common/custom_gui/buttons.txt"), CUSTOM_GUI)
		.expect("write custom gui");
	let text = PROJECT_MANIFEST;
	fs::write(&manifest, text).expect("write manifest");
	let mut server = StdioLsp::start(scratch.path());
	server.initialize();
	let uri = Url::from_file_path(&manifest).expect("manifest uri");
	server.open(&uri, text);
	let actions = server.code_actions(&uri);
	let action = actions
		.iter()
		.find(|action| {
			action["title"]
				.as_str()
				.is_some_and(|title| title.contains("my_button"))
		})
		.unwrap_or_else(|| {
			panic!(
				"an action naming the button: {actions:?}\nserver log:\n{}",
				server.logs().join("\n")
			)
		});
	assert!(
		action["title"]
			.as_str()
			.is_some_and(|title| title.contains("my_mod")),
		"the action names the mod: {action:?}"
	);
	let edits = action["edit"]["changes"][uri.as_str()]
		.as_array()
		.expect("the edits");
	assert_eq!(edits.len(), 1, "{edits:?}");
	let inserted = edits[0]["newText"].as_str().expect("the text");
	assert!(inserted.contains("mod = \"my_mod\""), "{inserted}");
	assert!(inserted.contains("button = \"my_button\""), "{inserted}");
}

struct StdioLsp {
	child: Child,
	stdin: ChildStdin,
	messages: Receiver<Result<Value, String>>,
	reader: Option<JoinHandle<()>>,
	next_id: u32,
	logs: Arc<Mutex<Vec<String>>>,
}

impl StdioLsp {
	fn start(scratch: &Path) -> Self {
		let mut command = Command::new(env!("CARGO_BIN_EXE_foch"));
		command
			.arg("lsp")
			.current_dir(scratch)
			.env("FOCH_CONFIG_DIR", scratch.join("config"))
			.env("FOCH_DATA_DIR", scratch.join("data"))
			.env("FOCH_CACHE_ROOT", scratch.join("cache"))
			.env("HOME", scratch.join("home"))
			.env("USERPROFILE", scratch.join("home"))
			.env("XDG_DATA_HOME", scratch.join("xdg-data"))
			.env("APPDATA", scratch.join("appdata"))
			.env("LOCALAPPDATA", scratch.join("local-appdata"))
			.env_remove("FOCH_CWTOOLS_SCHEMA_DIR")
			.env_remove("FOCH_LSP_TARGETS_JSON")
			.env_remove("FOCH_LSP_PROJECT_MANIFEST")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit());
		let manifest = scratch.join("foch.toml");
		if manifest.is_file() {
			command.env("FOCH_LSP_PROJECT_MANIFEST", &manifest);
		}
		let mut child = command.spawn().expect("spawn foch lsp");
		let stdin = child.stdin.take().expect("LSP stdin");
		let stdout = child.stdout.take().expect("LSP stdout");
		let (sender, messages) = mpsc::channel();
		let reader = thread::spawn(move || {
			let mut stdout = BufReader::new(stdout);
			loop {
				let message = read_message(&mut stdout).map_err(|err| err.to_string());
				let failed = message.is_err();
				if sender.send(message).is_err() || failed {
					break;
				}
			}
		});
		Self {
			child,
			stdin,
			messages,
			reader: Some(reader),
			next_id: 1,
			logs: Arc::new(Mutex::new(Vec::new())),
		}
	}

	fn send(&mut self, mut message: Value) {
		if message["params"].is_null() {
			message.as_object_mut().unwrap().remove("params");
		}
		let body = serde_json::to_vec(&message).expect("encode LSP message");
		write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).expect("LSP header");
		self.stdin.write_all(&body).expect("LSP body");
		self.stdin.flush().expect("flush LSP request");
	}

	fn notify(&mut self, method: &str, params: Value) {
		self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
	}

	fn request(&mut self, method: &str, params: Value) -> Value {
		let id = self.next_id;
		self.next_id += 1;
		self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
		let response = self.receive_until(|message| message["id"] == id);
		assert!(response.get("error").is_none(), "{method}: {response}");
		response.get("result").expect("LSP result").clone()
	}

	fn receive_until(&self, matches: impl Fn(&Value) -> bool) -> Value {
		let deadline = Instant::now() + Duration::from_secs(120);
		loop {
			let message = self
				.messages
				.recv_timeout(deadline.saturating_duration_since(Instant::now()))
				.expect("LSP response within 120 seconds")
				.expect("valid LSP frame");
			if message["method"] == "window/logMessage" {
				self.logs.lock().unwrap().push(
					message["params"]["message"]
						.as_str()
						.unwrap_or_default()
						.to_string(),
				);
			}
			if matches(&message) {
				return message;
			}
		}
	}

	/// What the server logged, for a failure to explain itself.
	fn logs(&self) -> Vec<String> {
		self.logs.lock().unwrap().clone()
	}

	fn initialize(&mut self) {
		let result = self.request(
			"initialize",
			json!({
				"processId": std::process::id(),
				"clientInfo": {"name": "foch-manifest-test", "version": "0.1.0"},
				"rootUri": null,
				"capabilities": {},
				"workspaceFolders": null,
			}),
		);
		assert!(result["capabilities"].is_object(), "{result}");
		self.notify("initialized", json!({}));
	}

	fn open(&mut self, uri: &Url, text: &str) {
		self.notify(
			"textDocument/didOpen",
			json!({
				"textDocument": {"uri": uri, "languageId": "toml", "version": 1, "text": text},
			}),
		);
	}

	/// The actions the server offers, once the workspace it reads is
	/// scanned.
	fn code_actions(&mut self, uri: &Url) -> Vec<Value> {
		let deadline = Instant::now() + Duration::from_secs(30);
		loop {
			let actions = self.code_actions_now(uri);
			if !actions.is_empty() || Instant::now() >= deadline {
				return actions;
			}
			std::thread::sleep(Duration::from_millis(100));
		}
	}

	fn code_actions_now(&mut self, uri: &Url) -> Vec<Value> {
		self.request(
			"textDocument/codeAction",
			json!({
				"textDocument": {"uri": uri},
				"range": {
					"start": {"line": 1, "character": 0},
					"end": {"line": 1, "character": 0},
				},
				"context": {"diagnostics": []},
			}),
		)
		.as_array()
		.cloned()
		.unwrap_or_default()
	}

	fn wait_for_diagnostics(&self, uri: &Url) -> Vec<Value> {
		let message = self.receive_until(|message| {
			message["method"] == "textDocument/publishDiagnostics"
				&& message["params"]["uri"] == uri.as_str()
		});
		message["params"]["diagnostics"]
			.as_array()
			.cloned()
			.unwrap_or_default()
	}
}

impl Drop for StdioLsp {
	fn drop(&mut self) {
		// Also runs when an assertion or timeout panics, so no server is left alive.
		let _ = self.child.kill();
		let _ = self.child.wait();
		if let Some(reader) = self.reader.take() {
			let _ = reader.join();
		}
	}
}

fn read_message(reader: &mut impl BufRead) -> std::io::Result<Value> {
	let mut length = None;
	loop {
		let mut header = String::new();
		if reader.read_line(&mut header)? == 0 {
			return Err(std::io::Error::new(
				std::io::ErrorKind::UnexpectedEof,
				"LSP stdout closed",
			));
		}
		if header == "\r\n" {
			break;
		}
		if let Some(value) = header.strip_prefix("Content-Length:") {
			length = Some(
				value
					.trim()
					.parse::<usize>()
					.map_err(std::io::Error::other)?,
			);
		}
	}
	let length = length
		.filter(|length| *length <= 4 * 1024 * 1024)
		.ok_or_else(|| std::io::Error::other("missing or oversized LSP Content-Length"))?;
	let mut body = vec![0; length];
	reader.read_exact(&mut body)?;
	serde_json::from_slice(&body).map_err(|err| std::io::Error::other(err.to_string()))
}
