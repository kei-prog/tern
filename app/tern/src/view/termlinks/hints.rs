//! Keyboard access to the same visible links as touch. No overlay or scan while
//! idle.
use stencil_ui::{Key, KeyPress};
use stencil_window::ClipboardData;

use super::{Document, Link, NodeId, P, Row, Tern, body_of, cells, hosts, open_link, scan};

/// Optional local viewer. Keep program-supplied OSC 8 links on the normal
/// confirmation path.
#[cfg(native)]
fn preview(link: &Link) -> bool {
	use std::{
		path::PathBuf,
		process::{Command, Stdio},
	};
	let Some(viewer) = std::env::var_os("TERN_HINT_PREVIEW")
		.map(PathBuf::from)
		.filter(|p| p.is_absolute())
	else {
		return false;
	};
	let mut cmd = Command::new(viewer);
	match link {
		Link::Url { url, hyperlink: false }
			if url.starts_with("https://") || url.starts_with("http://") =>
		{
			cmd.arg(url);
		},
		Link::Path { file, line, col, .. }
			if hosts::on_this_machine(file.host) && file.path.is_absolute() && file.path.is_file() =>
		{
			cmd.arg(&file.path);
			if let Some(n) = line {
				cmd.arg("--line").arg(n.to_string());
			}
			if let Some(n) = col {
				cmd.arg("--col").arg(n.to_string());
			}
		},
		_ => return false,
	}
	let Ok(mut child) = cmd
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
	else {
		return false;
	};
	stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
		if !child.wait().is_ok_and(|status| status.success()) {
			tracing::warn!("link preview exited unsuccessfully");
		}
	});
	true
}

const LETTERS: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

struct Hints {
	pane:    u64,
	copy:    bool,
	version: u64,
	offset:  usize,
	badges:  Vec<(NodeId, Link, String)>,
}

pub(in crate::view) fn active(ui: &Document) -> bool {
	ui.state::<Hints>(ui.root()).is_some()
}

fn clear(ui: &mut Document) {
	if let Some(hints) = ui.take_state::<Hints>(ui.root()) {
		for (node, ..) in hints.badges {
			if ui.contains(node) {
				ui.remove(node);
			}
		}
	}
}

pub(super) fn sync(app: &mut Tern) {
	let Some(h) = app.ui.state::<Hints>(app.ui.root()) else {
		return;
	};
	let screen = app
		.session
		.focused()
		.and_then(|p| p.term.as_ref().or(p.ended.as_ref()))
		.map(|t| t.screen());
	if app.session.focus_id() != Some(h.pane)
		|| screen.is_none_or(|s| s.version() != h.version || s.display_offset() != h.offset)
		|| !app.ui.contains(h.badges[0].0)
	{
		clear(&mut app.ui);
	}
}

pub(in crate::view) fn start(app: &mut Tern, copy: bool) {
	let ui = &mut app.ui;
	clear(ui);
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(pane) = app.session.pane(id) else {
		return;
	};
	let Some(term) = pane.term.as_ref().or(pane.ended.as_ref()) else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Some(body) = app.stage.pane_root(id).and_then(|n| body_of(ui, n)) else {
		return;
	};
	let screen = term.screen();
	let host = hosts::host_of(id);
	let cwd = pane.dir.host.is_none().then_some(pane.dir.path.as_path());
	let home = if hosts::on_this_machine(host) {
		crate::session::home_dir()
	} else {
		"~".into()
	};
	let mut marks = Vec::new();
	scan(&mut marks, &mut Row::default(), &mut String::new(), screen, host, cwd, &home);
	let offset = screen.display_offset();
	let origin = ui.rect(body).raw();
	let mut badges = Vec::new();
	handle.with_grid(ui, |grid, ui| {
		for m in marks {
			let width = u32::from(m.width.max(1));
			let row = m.row + (m.start / width) as u16;
			if !grid.row_shows(ui, row, offset) {
				continue;
			}
			let Some(r) = cells(ui, grid, row, m.start % width, 1) else {
				continue;
			};
			let node = ui.create(stencil_ui::Tag::Span);
			ui.add_class(node, "tn-link-hint");
			ui.set_attr(node, "aria-hidden", "true");
			ui.append(body, node);
			super::super::path_preview::attach(ui, node);
			ui.style(node)
				.set(P::Left, r.x - origin.x)
				.set(P::Top, r.y - origin.y);
			badges.push((node, m.link, String::new()));
		}
	});
	if badges.is_empty() {
		return;
	}
	let n = LETTERS.len();
	let double = badges.len() > n;
	for (i, (node, _, label)) in badges.iter_mut().enumerate() {
		if double {
			label.push(char::from(LETTERS[i / n]));
		}
		label.push(char::from(LETTERS[i % n]));
		ui.set_text(*node, label);
	}
	ui.set_state(ui.root(), Hints { pane: id, copy, version: screen.version(), offset, badges });
}

pub(in crate::view) fn key(app: &mut Tern, press: &KeyPress) -> bool {
	let ui = &mut app.ui;
	let Some(mut hints) = ui.take_state::<Hints>(ui.root()) else {
		return false;
	};
	let key = match press.latin_key() {
		Key::Char(c) => Some(c.to_ascii_lowercase()),
		Key::Other(code) if code.is_modifier() => {
			ui.set_state(ui.root(), hints);
			return true;
		},
		_ => None,
	};
	let mut chosen = None;
	hints.badges.retain_mut(|(node, link, label)| {
		if label.chars().next() == key && ui.contains(*node) {
			label.remove(0);
			if !label.is_empty() {
				ui.set_text(*node, label);
				return true;
			}
			chosen = Some(link.clone());
		}
		if ui.contains(*node) {
			ui.remove(*node);
		}
		false
	});
	if !hints.badges.is_empty() {
		ui.set_state(ui.root(), hints);
	} else if let Some(link) = chosen
		&& app.session.focus_id() == Some(hints.pane)
	{
		if hints.copy {
			let text = match link {
				Link::Url { url, .. } => url,
				Link::Path { written, .. } => written,
			};
			app.system
				.set_clipboard(ClipboardData { text: Some(text), ..ClipboardData::default() });
		} else {
			#[cfg(native)]
			if hosts::on_this_machine(hosts::host_of(hints.pane)) && preview(&link) {
				return true;
			}
			open_link(app, hints.pane, &link);
		}
	}
	true
}
