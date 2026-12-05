//! Windows HIDMaestro runtime. The .NET SDK stays in one private child process;
//! the session's input thread owns the pipes and never blocks the network task.
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use airhand_proto::session::{DisplayInfo, HidMouseState, InputEvent};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::HidStatus;
use crate::host::virtual_display::HidLease;

#[derive(Deserialize)]
struct Reply {
    version: u8,
    state: String,
    detail: Option<String>,
}

struct Runtime {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<String>,
}

impl Runtime {
    fn start() -> Result<Self> {
        let mut path = std::env::current_exe()?
            .with_file_name("hid")
            .join("airhand-hid.exe");
        #[cfg(debug_assertions)]
        if !path.is_file() {
            path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../windows-hid/publish/airhand-hid.exe");
        }
        let mut child = Command::new(&path)
            .arg("--stdio-v1")
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("start {}", path.display()))?;
        let input = child.stdin.take().context("HID stdin missing")?;
        let output = child.stdout.take().context("HID stdout missing")?;
        let (tx, replies) = mpsc::sync_channel(2);
        if let Err(e) = std::thread::Builder::new()
            .name("airhand-hid-read".into())
            .spawn(move || {
                for line in BufReader::new(output).lines() {
                    let Ok(line) = line else { break };
                    if line.len() > 4096 || tx.send(line).is_err() {
                        break;
                    }
                }
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }
        let runtime = Self {
            child,
            input,
            replies,
        };
        let greeting = runtime.replies.recv_timeout(Duration::from_secs(15))?;
        let greeting: Reply = serde_json::from_str(&greeting)?;
        if greeting.version != 1 || greeting.state != "ready" {
            bail!("Unsupported HID runtime protocol");
        }
        Ok(runtime)
    }

    fn request(&mut self, request: Value, timeout: Duration) -> Result<HidStatus> {
        serde_json::to_writer(&mut self.input, &request)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        let reply = self
            .replies
            .recv_timeout(timeout)
            .context("HID runtime did not respond")?;
        let reply: Reply = serde_json::from_str(&reply)?;
        if reply.version != 1 {
            bail!("Unsupported HID runtime protocol");
        }
        let state = match reply.state.as_str() {
            "off" => HidMouseState::Off,
            "missing" => HidMouseState::Missing,
            "on" => HidMouseState::On,
            "adminRequired" => HidMouseState::AdminRequired,
            "failed" => HidMouseState::Failed,
            _ => bail!("Unknown HID runtime state: {}", reply.state),
        };
        Ok((state, reply.detail))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // Forced consumer exit is covered by the UMDF2 release guarantee, even
        // when the pipe is stuck and a graceful release cannot complete.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct HidMouse {
    runtime: Option<Runtime>,
    pub status: HidStatus,
    selected: bool,
    lease: Option<HidLease>,
}

impl HidMouse {
    pub fn new() -> Self {
        // Default input must not wait for .NET startup or a driver scan. Detect
        // installation only when the user selects the optional backend.
        Self {
            runtime: None,
            status: (HidMouseState::Off, None),
            selected: false,
            lease: None,
        }
    }

    pub fn set(&mut self, enabled: bool, install: bool) {
        // Injector releases both backends before calling this method.
        self.selected = enabled;
        let result = (|| -> Result<HidStatus> {
            if enabled && self.lease.is_none() {
                self.lease = Some(HidLease::acquire()?);
            }
            if !enabled {
                self.runtime = None;
                return Ok((HidMouseState::Off, None));
            }
            if self.runtime.is_none() {
                self.runtime = Some(Runtime::start()?);
            }
            let runtime = self.runtime.as_mut().unwrap();
            if install {
                let status = runtime.request(json!({"op":"install"}), Duration::from_secs(150))?;
                if status.0 != HidMouseState::Off {
                    return Ok(status);
                }
            }
            runtime.request(json!({"op":"enable"}), Duration::from_secs(20))
        })();
        self.status = match result {
            Ok(status) => status,
            Err(e) => (HidMouseState::Failed, Some(format!("{e:#}"))),
        };
        if self.status.0 != HidMouseState::On {
            // Tear down devices before letting another controller start privacy.
            if self.status.0 == HidMouseState::Failed {
                self.runtime = None;
            }
            self.lease = None;
            if matches!(
                self.status.0,
                HidMouseState::Missing | HidMouseState::AdminRequired
            ) {
                self.selected = false;
            }
        }
        if !enabled {
            self.selected = false;
            self.status = (HidMouseState::Off, self.status.1.take());
        }
    }

    /// true: consumed (or deliberately stopped after a failure), never replayed
    /// through SendInput. Keyboard events keep their original path.
    pub fn handle(&mut self, event: &InputEvent, display: &DisplayInfo) -> bool {
        if !self.selected
            || !matches!(
                event,
                InputEvent::MouseMove { .. }
                    | InputEvent::MouseDelta { .. }
                    | InputEvent::MouseButton { .. }
                    | InputEvent::Wheel { .. }
            )
        {
            return false;
        }
        if self.status.0 != HidMouseState::On {
            return true;
        }
        let result = if !display.primary {
            Err(anyhow::anyhow!(
                "HID mouse Beta supports the primary display only. Switch HID off to control other displays."
            ))
        } else {
            self.runtime
                .as_mut()
                .context("HID runtime exited")
                .and_then(|r| {
                    r.request(json!({"op":"input", "event":event}), Duration::from_secs(2))
                })
        };
        match result {
            Ok(status) if status.0 == HidMouseState::On => {}
            result => {
                self.status = match result {
                    Ok(status) => status,
                    Err(e) => (HidMouseState::Failed, Some(format!("{e:#}"))),
                };
                self.runtime = None;
                self.lease = None;
            }
        }
        true
    }

    pub fn release(&mut self) {
        if self.status.0 == HidMouseState::On {
            let result = self
                .runtime
                .as_mut()
                .context("HID runtime exited")
                .and_then(|r| r.request(json!({"op":"release"}), Duration::from_secs(2)));
            match result {
                Ok(status) if status.0 == HidMouseState::On => {}
                result => {
                    self.status = match result {
                        Ok(status) => status,
                        Err(e) => (HidMouseState::Failed, Some(format!("{e:#}"))),
                    };
                    self.runtime = None;
                    self.lease = None;
                }
            }
        }
    }
}
