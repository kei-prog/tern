//! Keyboard access to the same visible links as touch. No overlay or scan while
//! idle.
use stencil_ui::{Key, KeyPress};
use stencil_window::ClipboardData;

use super::{Document, Link, NodeId, P, Row, Tern, body_of, cells, hosts, open_link, scan};

/// Optional local viewer. Keep program-supplied OSC 8 links on the normal
/// confirmation path.
#[cfg(native)]
fn preview(app: &Tern, pane: u64, link: &Link) -> bool {
	use super::super::file;
	let host = hosts::host_of(pane);
	if !hosts::on_this_machine(host) {
		return false;
	}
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
	let target = match link {
		Link::Url { url, .. } if url.starts_with("https://") || url.starts_with("http://") => {
			cmd.arg(url);
			None
		},
		Link::Url { url, .. } => {
			let Some(path) = file::file_url(url, host, file::pane_dir(app, pane))
				.or_else(|| file::link_path(app, pane, url))
			else {
				return false;
			};
			Some(path)
		},
		Link::Path { file, line, col, .. } if hosts::on_this_machine(file.host) => {
			Some((file.path.clone(), *line, *col))
		},
		_ => return false,
	};
	if let Some((path, line, col)) = target {
		if !path.is_absolute() || !(path.is_file() || path.is_dir()) {
			return false;
		}
		cmd.arg(path);
		if let Some(n) = line {
			cmd.arg("--line").arg(n.to_string());
		}
		if let Some(n) = col {
			cmd.arg("--col").arg(n.to_string());
		}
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

/// An explicit hyperlink may have no URL-shaped text at all. Join styled
/// runs and wrapped rows, and never suggest a different target underneath.
fn supplement(
	marks: &mut Vec<super::Mark>,
	screen: &super::Screen,
	host: hosts::HostId,
	cwd: Option<&std::path::Path>,
) {
	use super::{FileRef, Link, MAX_MARKS, Mark};
	let width = screen.cols().max(1);
	let base = |r: u16| u32::from(r) * u32::from(width);
	let mut explicit: Vec<Mark> = Vec::new();
	for row in 0..screen.rows() {
		for run in screen.runs(row) {
			if run.link == 0 || run.cols == 0 {
				continue;
			}
			let Some(url) = screen.hyperlink(run.link) else {
				continue;
			};
			let start = u32::from(run.col);
			let end = start + u32::from(run.cols);
			if let Some(prev) = explicit.last_mut()
				&& base(prev.row) + prev.end == base(row) + start
				&& (start != 0 || (row > 0 && screen.wrapped(row - 1)))
				&& matches!(&prev.link, Link::Url {url: old,..} if old == url)
			{
				prev.end += u32::from(run.cols);
				continue;
			}
			explicit.push(Mark {
				row,
				width,
				start,
				end,
				link: Link::Url { url: url.to_owned(), hyperlink: true },
			});
			if explicit.len() == MAX_MARKS {
				*marks = explicit;
				return;
			}
		}
	}
	let overlaps = |a: &Mark, b: &Mark| {
		base(a.row) + a.start < base(b.row) + b.end && base(b.row) + b.start < base(a.row) + a.end
	};
	marks.retain(|m| !explicit.iter().any(|h| overlaps(h, m)));
	marks.truncate(MAX_MARKS - explicit.len());
	marks.extend(explicit);
	// Check bare names against one bounded local directory listing, not a
	// filesystem request for every word or a lookup on the wrong host.
	if let Some(cwd) = cwd.filter(|_| hosts::on_this_machine(host))
		&& marks.len() < MAX_MARKS
		&& let Ok(entries) = std::fs::read_dir(cwd)
	{
		let names: stencil_hash::HashSet<_> = entries
			.take(4096)
			.flatten()
			.filter_map(|e| e.file_name().into_string().ok())
			.collect();
		let mut line = Row::default();
		for row in 0..screen.rows() {
			line.read(screen, row, 1);
			let mut i = 0;
			while i < line.chars.len() && marks.len() < MAX_MARKS {
				if super::breaks(line.chars[i]) {
					i += 1;
					continue;
				}
				let start = i;
				while i < line.chars.len() && !super::breaks(line.chars[i]) {
					i += 1;
				}
				let token = &line.chars[start..i];
				let Some(found) = stencil_termview::pathlink::whole(token) else {
					continue;
				};
				let written: String = token[found.path].iter().collect();
				if !names.contains(&written) {
					continue;
				}
				let file = FileRef { host, path: cwd.join(&written) };
				let m = Mark {
					row,
					width,
					start: line.cells[start + found.span.start],
					end: line.cells[start + found.span.end],
					link: Link::Path { file, written, line: found.line, col: found.col },
				};
				if !marks.iter().any(|h| overlaps(h, &m)) {
					marks.push(m);
				}
			}
		}
	}
	marks.sort_by_key(|m| base(m.row) + m.start);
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
	supplement(&mut marks, screen, host, cwd);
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
			if let Link::Url { url, hyperlink: true } = &link {
				let target = link.clone();
				super::super::ask::hyperlink(app, url, move |app| {
					if !preview(app, hints.pane, &target)
						&& let Link::Url { url, .. } = target
					{
						super::super::open_url(app, hints.pane, &url, stencil_ui::Modifiers::default());
					}
				});
				return true;
			}
			#[cfg(native)]
			if preview(app, hints.pane, &link) {
				return true;
			}
			#[cfg(native)]
			if let Link::Path { file, .. } = &link
				&& hosts::on_this_machine(file.host)
				&& file.path.is_dir()
			{
				super::super::files::open_dir(app, file);
				return true;
			}
			open_link(app, hints.pane, &link);
		}
	}
	true
}
