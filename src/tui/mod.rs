// SPDX-License-Identifier: GPL-3.0-only
//! The terminal and Qt windows use the same local account helper and exact reviews.
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    widgets::{List, ListState, Paragraph, Wrap},
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

fn request(command: Value) -> io::Result<Value> {
    let executable = std::env::current_exe()?;
    let suffix = if executable
        .file_stem()
        .is_some_and(|s| s == "centeral-tui-debug")
    {
        "-debug"
    } else {
        ""
    };
    let helper = executable.with_file_name(format!(
        "centeral-account{suffix}{}",
        std::env::consts::EXE_SUFFIX
    ));
    let mut process = Command::new(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let input = process
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Missing input"))?
        .write_all(&serde_json::to_vec(&command)?);
    let output = process.wait_with_output()?;
    input?;
    if !output.status.success() {
        return Err(io::Error::other("Account helper failed"));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn label(field: &Value) -> String {
    field
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}
#[derive(Default)]
struct Page {
    apps: bool,
    owner: Value,
    rows: Vec<Value>,
    list: ListState,
    notice: String,
}
impl Page {
    fn refresh(&mut self) -> io::Result<()> {
        self.rows.clear();
        self.list = ListState::default();
        let status = request(json!({"op":"status"}))?;
        self.owner = status["owner"].clone();
        if self.owner.as_str().unwrap_or_default().is_empty() {
            self.notice = if status["offline"] == true {
                "Start the MySync provider."
            } else {
                "Open MySync to set up this device."
            }
            .into();
            return Ok(());
        }
        let reply = if self.apps {
            request(json!({"op":"registrations","owner":self.owner}))?
        } else {
            status
        };
        for key in if self.apps {
            &["registered_apps"][..]
        } else {
            &["requests", "devices"][..]
        } {
            self.rows
                .extend(reply[*key].as_array().into_iter().flatten().cloned());
        }
        if !self.rows.is_empty() {
            self.list.select(Some(0));
        }
        self.notice = if reply["error"].is_string() {
            label(&reply["error"])
        } else if self.rows.is_empty() {
            "No entries".into()
        } else {
            String::new()
        };
        Ok(())
    }
    fn action(&self, key: KeyCode) -> Option<Value> {
        let row = self.rows.get(self.list.selected()?)?;
        let op = match key {
            KeyCode::Char('a') if row["short"].is_string() => "accept",
            KeyCode::Char('d') if row["short"].is_string() => "deny",
            KeyCode::Delete if self.apps && row["registration"].is_string() => "removeapp",
            KeyCode::Delete if row["local"] == false => "revoke",
            _ => return None,
        };
        let mut cmd = json!({"op":op,"owner":self.owner,"id":row["id"]});
        if self.apps {
            cmd["registration"] = row["registration"].clone()
        }
        Some(cmd)
    }
}
fn title(row: &Value) -> String {
    if row["display_name"].is_string() {
        return format!("{}   {}", label(&row["display_name"]), label(&row["id"]));
    }
    let state = if row["local"] == true {
        "This device"
    } else if row["short"].is_string() {
        "Pending"
    } else {
        "Linked"
    };
    let id = if row["short"].is_string() {
        label(&row["short"])
    } else {
        label(&row["id"]).chars().take(12).collect()
    };
    format!(
        "{}   {}   {state}   {id}",
        label(&row["name"]),
        label(&row["platform"])
    )
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    enable_raw_mode()?;
    let _guard = Screen;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut page = Page::default();
    page.refresh()?;
    let mut confirm: Option<Value> = None;
    let mut invite: Option<(String, Instant)> = None;
    loop {
        terminal.draw(|frame|{
            let [heading,body,message,help]=Layout::vertical([Constraint::Length(2),Constraint::Min(1),Constraint::Length(3),Constraint::Length(2)]).areas(frame.area());
            frame.render_widget(Paragraph::new(if page.apps {" MySync    Devices    [Apps]"}else{" MySync    [Devices]    Apps"}).style(Style::default().add_modifier(Modifier::BOLD)),heading);
            if let Some((code,_))=&invite{
                frame.render_widget(Paragraph::new(format!("Private invite\n{code}\n\nPress any key to hide")).wrap(Wrap{trim:false}),body);
            }else{
                let list=List::new(page.rows.iter().map(title)).highlight_symbol("> ").highlight_style(Style::default().add_modifier(Modifier::REVERSED));
                frame.render_stateful_widget(list,body,&mut page.list);
                frame.render_widget(Paragraph::new(page.notice.as_str()).wrap(Wrap{trim:false}),message);
                frame.render_widget(Paragraph::new(if page.apps {"Tab Devices    Del Remove    r Refresh    q Quit"} else {"Tab Apps    i Invite    Del Remove    a Approve    d Deny    r Refresh    q Quit"}).wrap(Wrap{trim:false}),help);
            }
        })?;
        if let Some((_, deadline)) = &invite {
            if !event::poll(deadline.saturating_duration_since(Instant::now()))? {
                invite = None;
                continue;
            }
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('q')
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            break;
        }
        if invite.take().is_some() {
            continue;
        }
        if let Some(cmd) = confirm.take() {
            page.notice.clear();
            if key.code == KeyCode::Char('y') {
                let reply = request(cmd)?;
                page.refresh()?;
                if reply["error"].is_string() {
                    page.notice = label(&reply["error"])
                }
            }
            continue;
        }
        match key.code {
            KeyCode::Tab => {
                page.apps = !page.apps;
                page.refresh()?
            }
            KeyCode::Char('r') => page.refresh()?,
            KeyCode::Up => page.list.select_previous(),
            KeyCode::Down => page.list.select_next(),
            KeyCode::Char('i')
                if !page.apps && !page.owner.as_str().unwrap_or_default().is_empty() =>
            {
                let start = Instant::now();
                let reply = request(json!({"op":"invite","owner":page.owner}))?;
                if reply["code"].is_string() {
                    invite = Some((label(&reply["code"]), start + Duration::from_secs(300)))
                } else {
                    page.notice = label(&reply["error"])
                }
            }
            _ => {
                if let Some(cmd) = page.action(key.code) {
                    page.notice = match cmd["op"].as_str() {
                        Some("removeapp") => "Remove selected app and its synced data?",
                        Some("accept") => "Approve selected request?",
                        Some("deny") => "Deny selected request?",
                        _ => "Remove selected device?",
                    }
                    .to_owned()
                        + "   y Confirm   Esc Cancel";
                    confirm = Some(cmd)
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removal_targets_only_the_selected_registration_or_remote_device() {
        let mut page = Page::default();
        page.rows = vec![
            json!({"local":true}),
            json!({"local":false,"id":"remote"}),
            json!({"short":"request"}),
        ];
        page.list.select(Some(0));
        assert!(page.action(KeyCode::Delete).is_none());
        page.list.select(Some(1));
        assert_eq!(page.action(KeyCode::Delete).unwrap()["id"], "remote");
        page.list.select(Some(2));
        assert!(page.action(KeyCode::Delete).is_none());
        page.apps = true;
        page.rows = vec![
            json!({"display_name":"A","id":"1","registration":"rev1"}),
            json!({"display_name":"A","id":"2","registration":"rev2"}),
        ];
        page.list.select(Some(1));
        let cmd = page.action(KeyCode::Delete).unwrap();
        assert_eq!(cmd["id"], "2");
        assert_eq!(cmd["registration"], "rev2");
    }
}
