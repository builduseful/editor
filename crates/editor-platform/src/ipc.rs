//! Wire protocol for local IPC between the `editor` CLI (and agents driving it) and a running
//! GUI: `status`, `open`, `goto`, `select`, `insert`, `find`, `save`, `undo`, `redo`,
//! `action`, and `close`/`quit`. The transport (a per-user socket) lives in `editor-os`.

use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcCommand {
    Status,
    Open(PathBuf),
    OpenFolder(PathBuf),
    Goto {
        line_1based: usize,
        col_bytes: usize,
    },
    Select {
        start_line: usize,
        start_col: usize,
        end_line: usize,
        end_col: usize,
    },
    Insert {
        text: String,
    },
    Find {
        query: String,
        replace: Option<String>,
        case_sensitive: bool,
        replace_all: bool,
        close: bool,
    },
    Save {
        as_path: Option<PathBuf>,
    },
    Split {
        path: Option<PathBuf>,
    },
    Unsplit,
    FocusPane(usize),
    Action(String),
    Quit {
        force: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcReply {
    Pong,
    Opened,
    Quitting,
    Prompting,
    Json(String),
    Error(String),
}

/// Lossless single-line escaping for wire payloads (`\` -> `\\`, `\n` -> `\n`, `\r` -> `\r`, `\t` -> `\t`).
pub(crate) fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

impl IpcCommand {
    pub fn to_wire(&self) -> String {
        match self {
            IpcCommand::Status => "STATUS\n".to_string(),
            IpcCommand::Open(p) => format!("OPEN {}\n", escape_field(&p.to_string_lossy())),
            IpcCommand::OpenFolder(p) => {
                format!("OPEN_FOLDER {}\n", escape_field(&p.to_string_lossy()))
            }
            IpcCommand::Goto {
                line_1based,
                col_bytes,
            } => format!("GOTO {line_1based} {col_bytes}\n"),
            IpcCommand::Select {
                start_line,
                start_col,
                end_line,
                end_col,
            } => format!("SELECT {start_line} {start_col} {end_line} {end_col}\n"),
            IpcCommand::Insert { text } => format!("INSERT {}\n", escape_field(text)),
            IpcCommand::Find {
                query,
                replace,
                case_sensitive,
                replace_all,
                close,
            } => {
                let flags = u8::from(*case_sensitive)
                    | (u8::from(*replace_all) << 1)
                    | (u8::from(*close) << 2)
                    | (u8::from(replace.is_some()) << 3);
                let q = escape_field(query);
                if let Some(rep) = replace {
                    format!("FIND {flags}\t{q}\t{}\n", escape_field(rep))
                } else {
                    format!("FIND {flags}\t{q}\n")
                }
            }
            IpcCommand::Save { as_path: None } => "SAVE\n".to_string(),
            IpcCommand::Save { as_path: Some(p) } => {
                format!("SAVE_AS {}\n", escape_field(&p.to_string_lossy()))
            }
            IpcCommand::Split { path: None } => "SPLIT\n".to_string(),
            IpcCommand::Split { path: Some(p) } => {
                format!("SPLIT {}\n", escape_field(&p.to_string_lossy()))
            }
            IpcCommand::Unsplit => "UNSPLIT\n".to_string(),
            IpcCommand::FocusPane(idx) => format!("FOCUS_PANE {idx}\n"),
            IpcCommand::Action(name) => format!("ACTION {}\n", escape_field(name)),
            IpcCommand::Quit { force: false } => "QUIT\n".to_string(),
            IpcCommand::Quit { force: true } => "QUIT_FORCE\n".to_string(),
        }
    }

    pub fn from_wire(line: &str) -> Option<Self> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "STATUS" {
            return Some(IpcCommand::Status);
        }
        if trimmed == "SAVE" {
            return Some(IpcCommand::Save { as_path: None });
        }
        if trimmed == "SPLIT" {
            return Some(IpcCommand::Split { path: None });
        }
        if trimmed == "UNSPLIT" {
            return Some(IpcCommand::Unsplit);
        }
        if let Some(rest) = trimmed.strip_prefix("SPLIT ") {
            return Some(IpcCommand::Split {
                path: Some(PathBuf::from(unescape_field(rest))),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("FOCUS_PANE ") {
            let idx: usize = rest.trim().parse().ok()?;
            return Some(IpcCommand::FocusPane(idx));
        }
        if trimmed == "QUIT" {
            return Some(IpcCommand::Quit { force: false });
        }
        if trimmed == "QUIT_FORCE" {
            return Some(IpcCommand::Quit { force: true });
        }
        if let Some(rest) = trimmed.strip_prefix("OPEN ") {
            return Some(IpcCommand::Open(PathBuf::from(unescape_field(rest))));
        }
        if let Some(rest) = trimmed.strip_prefix("OPEN_FOLDER ") {
            return Some(IpcCommand::OpenFolder(PathBuf::from(unescape_field(rest))));
        }
        if let Some(rest) = trimmed.strip_prefix("SAVE_AS ") {
            return Some(IpcCommand::Save {
                as_path: Some(PathBuf::from(unescape_field(rest))),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("GOTO ") {
            let mut it = rest.split_whitespace();
            let line_1based = it.next()?.parse().ok()?;
            let col_bytes = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            return Some(IpcCommand::Goto {
                line_1based,
                col_bytes,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("SELECT ") {
            let mut it = rest.split_whitespace();
            let start_line = it.next()?.parse().ok()?;
            let start_col = it.next()?.parse().ok()?;
            let end_line = it.next()?.parse().ok()?;
            let end_col = it.next()?.parse().ok()?;
            return Some(IpcCommand::Select {
                start_line,
                start_col,
                end_line,
                end_col,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("INSERT ") {
            return Some(IpcCommand::Insert {
                text: unescape_field(rest),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("FIND ") {
            let mut parts = rest.split('\t');
            let flags: u8 = parts.next()?.parse().ok()?;
            let query = unescape_field(parts.next().unwrap_or(""));
            let has_replace = (flags & 8) != 0;
            let replace = if has_replace {
                Some(unescape_field(parts.next().unwrap_or("")))
            } else {
                None
            };
            return Some(IpcCommand::Find {
                query,
                replace,
                case_sensitive: (flags & 1) != 0,
                replace_all: (flags & 2) != 0,
                close: (flags & 4) != 0,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("ACTION ") {
            return Some(IpcCommand::Action(unescape_field(rest)));
        }
        None
    }
}

impl IpcReply {
    pub fn to_wire(&self) -> String {
        match self {
            IpcReply::Pong => "OK PONG\n".to_string(),
            IpcReply::Opened => "OK OPENED\n".to_string(),
            IpcReply::Quitting => "OK QUITTING\n".to_string(),
            IpcReply::Prompting => "OK PROMPTING\n".to_string(),
            IpcReply::Json(j) => format!("OK_JSON {}\n", j.replace('\n', " ")),
            IpcReply::Error(m) => format!("ERR {}\n", m.replace('\n', " ")),
        }
    }

    pub fn from_wire(line: &str) -> Self {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        match trimmed {
            "OK PONG" => IpcReply::Pong,
            "OK OPENED" => IpcReply::Opened,
            "OK QUITTING" => IpcReply::Quitting,
            "OK PROMPTING" => IpcReply::Prompting,
            other => {
                if let Some(j) = other.strip_prefix("OK_JSON ") {
                    IpcReply::Json(j.to_string())
                } else if let Some(msg) = other.strip_prefix("ERR ") {
                    IpcReply::Error(msg.to_string())
                } else {
                    IpcReply::Error(format!("unexpected reply: {other}"))
                }
            }
        }
    }
}

/// A command received from a client. The connection travels with it, so `respond` writes the
/// reply synchronously: once it returns, the reply is on the wire (safe to quit right after).
/// Dropping it without responding closes the connection (the client sees no reply).
pub struct PendingIpc {
    pub cmd: IpcCommand,
    out: Box<dyn std::io::Write + Send>,
}

impl PendingIpc {
    /// Pair a received command with the connection its reply goes back on (transports only).
    pub fn new(cmd: IpcCommand, out: Box<dyn std::io::Write + Send>) -> Self {
        Self { cmd, out }
    }

    pub fn respond(mut self, reply: IpcReply) {
        let _ = self.out.write_all(reply.to_wire().as_bytes());
        let _ = self.out.flush();
    }
}

/// Commands from local clients, read on the main thread by the app. Dropping it stops the
/// transport and removes its endpoint (e.g. the socket file).
pub struct IpcInbox {
    rx: std::sync::mpsc::Receiver<PendingIpc>,
    _transport: Box<dyn Send>,
}

impl IpcInbox {
    /// `transport` is kept alive (and dropped) with the inbox.
    pub fn new(rx: std::sync::mpsc::Receiver<PendingIpc>, transport: Box<dyn Send>) -> Self {
        Self {
            rx,
            _transport: transport,
        }
    }

    pub fn try_recv(&self) -> Option<PendingIpc> {
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_encoding_round_trips_multiline_text_and_find() {
        let cmds = [
            IpcCommand::Status,
            IpcCommand::Open(PathBuf::from("/tmp/a b/file.rs")),
            IpcCommand::Goto {
                line_1based: 42,
                col_bytes: 8,
            },
            IpcCommand::Select {
                start_line: 1,
                start_col: 0,
                end_line: 3,
                end_col: 5,
            },
            IpcCommand::Insert {
                text: "line1\n\tline2 🚀\\end".to_string(),
            },
            IpcCommand::Find {
                query: "foo\tbar".to_string(),
                replace: Some("baz\nqux".to_string()),
                case_sensitive: true,
                replace_all: true,
                close: false,
            },
            IpcCommand::Save {
                as_path: Some(PathBuf::from("/tmp/out.rs")),
            },
            IpcCommand::Split {
                path: Some(PathBuf::from("/tmp/right pane.rs")),
            },
            IpcCommand::Split { path: None },
            IpcCommand::Unsplit,
            IpcCommand::FocusPane(1),
            IpcCommand::Action("toggle-wrap".to_string()),
            IpcCommand::Quit { force: true },
        ];
        for c in cmds {
            let wire = c.to_wire();
            assert_eq!(IpcCommand::from_wire(&wire), Some(c));
        }
    }
}
