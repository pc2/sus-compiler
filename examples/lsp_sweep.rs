//! Opens the given files in the LSP like the editor does, then sends every position-based request at every semantic token.
//!
//! The arguments are the `.sus` files to sweep. The compiler under test is the one in this repository, it is (re)built first:
//!
//! ```sh
//! cargo run --example lsp_sweep -- test.sus test_old.sus test_latencies.sus
//! ```
//!
//! Exits with code 1 at the first request that kills the server, after printing which request it was,
//! and the lines of the server's stderr that say why.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{Receiver, channel};

use lsp_server::{Message, Notification, Request, RequestId, Response};
use lsp_types::*;

/// Lines of the server's stderr containing one of these are shown when it crashes
const CRASH_LINE_MARKERS: [&str; 4] = ["panicked", "internal error", "same size", "Duplicate"];

struct LspServer {
    process: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Receives everything the server wrote to stderr, once it has exited
    stderr: Receiver<Vec<u8>>,
    last_request_id: i32,
}

impl LspServer {
    /// Builds the compiler of this repository, and starts it as LSP server
    fn start(files: &[PathBuf]) -> Self {
        // Separate from the `cargo run` below, to show the build's progress and errors
        let build = Command::new("cargo").arg("build").status().unwrap();
        assert!(build.success(), "Could not build the compiler");

        let mut process = Command::new("cargo")
            .args(["run", "--quiet", "--"])
            .args(["--lsp", "--stdio", "--no-redump", "--feature", "xpm"])
            .args(files)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = process.stdin.take().unwrap();
        let stdout = BufReader::new(process.stdout.take().unwrap());
        let mut stderr = process.stderr.take().unwrap();
        // The server logs to stderr, it has to be drained continuously or the server blocks on a full pipe
        let (stderr_sender, stderr_receiver) = channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            stderr.read_to_end(&mut output).unwrap();
            stderr_sender.send(output).unwrap();
        });
        Self {
            process,
            stdin,
            stdout,
            stderr: stderr_receiver,
            last_request_id: 10,
        }
    }

    fn notify<N: notification::Notification>(&mut self, params: N::Params) {
        let notification = Notification::new(N::METHOD.to_owned(), params);
        Message::Notification(notification)
            .write(&mut self.stdin)
            .unwrap();
    }

    fn send_request<R: request::Request>(&mut self, params: R::Params) -> RequestId {
        self.last_request_id += 1;
        let id = RequestId::from(self.last_request_id);
        Message::Request(Request::new(id.clone(), R::METHOD.to_owned(), params))
            .write(&mut self.stdin)
            .unwrap();
        id
    }

    /// Skips everything else the server sends (diagnostics, its own requests), [None] if the server died before responding
    fn wait_for_response(&mut self, id: &RequestId) -> Option<Response> {
        loop {
            match Message::read(&mut self.stdout).unwrap()? {
                Message::Response(response) if response.id == *id => return Some(response),
                _ => {}
            }
        }
    }

    /// `what` describes the request, for when it crashes the server
    fn request<R: request::Request>(&mut self, params: R::Params, what: impl Display) -> Response {
        let id = self.send_request::<R>(params);
        match self.wait_for_response(&id) {
            Some(response) => response,
            None => self.report_crash(what),
        }
    }

    fn report_crash(&self, what: impl Display) -> ! {
        println!("CRASH at {what}");
        // The server's stdout closed, so it has exited, and so its stderr is complete
        let stderr = self.stderr.recv().unwrap();
        for line in String::from_utf8_lossy(&stderr).lines() {
            if CRASH_LINE_MARKERS.iter().any(|m| line.contains(m)) {
                println!("   {line}");
            }
        }
        std::process::exit(1)
    }
}

/// The start and end of every semantic token, as (line, character)
fn semantic_token_boundaries(tokens: &[SemanticToken]) -> BTreeSet<(u32, u32)> {
    let mut positions = BTreeSet::new();
    let mut line = 0;
    let mut character = 0;
    for token in tokens {
        if token.delta_line != 0 {
            line += token.delta_line;
            character = token.delta_start;
        } else {
            character += token.delta_start;
        }
        positions.insert((line, character));
        positions.insert((line, character + token.length));
    }
    positions
}

fn main() {
    let files: Vec<PathBuf> = std::env::args()
        .skip(1)
        .map(|f| std::fs::canonicalize(f).unwrap())
        .collect();

    let mut server = LspServer::start(&files);

    let initialize_id = server.send_request::<request::Initialize>(InitializeParams::default());
    server.wait_for_response(&initialize_id);
    server.notify::<notification::Initialized>(InitializedParams {});

    let mut total = 0;
    for file in &files {
        let file_name = file.file_name().unwrap().to_str().unwrap();
        let file_path = file.to_str().unwrap();
        let uri = Uri::from_str(&format!("file://{file_path}")).unwrap();
        let text_document = TextDocumentIdentifier { uri: uri.clone() };

        server.notify::<notification::DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri,
                language_id: "sus".to_owned(),
                version: 1,
                text: std::fs::read_to_string(file).unwrap(),
            },
        });

        let tokens = server.request::<request::SemanticTokensFullRequest>(
            SemanticTokensParams {
                text_document: text_document.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            format_args!("{file_path} semanticTokens"),
        );
        let tokens: SemanticTokens =
            serde_json::from_value(tokens.response_result.unwrap()).unwrap();

        let positions = semantic_token_boundaries(&tokens.data);
        for &(line, character) in &positions {
            let position = TextDocumentPositionParams {
                text_document: text_document.clone(),
                position: Position { line, character },
            };
            let place = format!("{file_name}:{}:{}", line + 1, character + 1);

            server.request::<request::HoverRequest>(
                HoverParams {
                    text_document_position_params: position.clone(),
                    work_done_progress_params: Default::default(),
                },
                format_args!("{place} hover"),
            );
            server.request::<request::GotoDefinition>(
                GotoDefinitionParams {
                    text_document_position_params: position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                format_args!("{place} definition"),
            );
            server.request::<request::DocumentHighlightRequest>(
                DocumentHighlightParams {
                    text_document_position_params: position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                format_args!("{place} documentHighlight"),
            );
            server.request::<request::References>(
                ReferenceParams {
                    text_document_position: position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: ReferenceContext {
                        include_declaration: true,
                    },
                },
                format_args!("{place} references"),
            );
            server.request::<request::Rename>(
                RenameParams {
                    text_document_position: position.clone(),
                    new_name: "renamed_by_sweep".to_owned(),
                    work_done_progress_params: Default::default(),
                },
                format_args!("{place} rename"),
            );
            server.request::<request::Completion>(
                CompletionParams {
                    text_document_position: position,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                },
                format_args!("{place} completion"),
            );
        }
        total += positions.len();
        println!("{file_name} ok: {} positions", positions.len());
    }
    println!("all ok, {total} positions x 6 requests");
    server.process.kill().unwrap();
}
