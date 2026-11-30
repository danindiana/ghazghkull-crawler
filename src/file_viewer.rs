use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const PREVIEW_MAX_BYTES: u64 = 128 * 1024; // 128 KiB instant preview cap
const PREVIEW_MAX_LINES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Name,
    SizeDesc,
    ModifiedDesc,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            SortMode::Name => SortMode::SizeDesc,
            SortMode::SizeDesc => SortMode::ModifiedDesc,
            SortMode::ModifiedDesc => SortMode::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Name => "Name",
            SortMode::SizeDesc => "Size",
            SortMode::ModifiedDesc => "Newest",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerFocus {
    FileList,
    Preview,
}

#[derive(Clone, Debug)]
pub struct DirEntryItem {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: SystemTime,
}

pub struct FileViewerState {
    pub current_dir: PathBuf,
    pub default_output_dir: PathBuf,
    entries: Vec<DirEntryItem>,
    filtered_indices: Vec<usize>,
    pub list_state: ListState,
    pub sort_mode: SortMode,
    pub focus: ViewerFocus,
    pub filter_text: String,
    pub filter_editing: bool,

    // Preview cache for the currently selected file
    preview_path: Option<PathBuf>,
    preview_file_size: u64,
    preview_truncated: bool,
    preview_is_binary: bool,
    preview_lines: Vec<String>,
    preview_error: Option<String>,
    pub preview_scroll: usize,
}

impl FileViewerState {
    pub fn new(initial_dir: PathBuf) -> Self {
        let dir = if initial_dir.is_dir() {
            initial_dir
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };
        let mut st = Self {
            current_dir: dir.clone(),
            default_output_dir: dir,
            entries: Vec::new(),
            filtered_indices: Vec::new(),
            list_state: ListState::default(),
            sort_mode: SortMode::Name,
            focus: ViewerFocus::FileList,
            filter_text: String::new(),
            filter_editing: false,
            preview_path: None,
            preview_file_size: 0,
            preview_truncated: false,
            preview_is_binary: false,
            preview_lines: Vec::new(),
            preview_error: None,
            preview_scroll: 0,
        };
        st.reload_dir();
        st
    }

    pub fn reload_dir(&mut self) {
        self.entries.clear();
        if let Ok(read_dir) = fs::read_dir(&self.current_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = entry.metadata().ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let modified = meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);

                self.entries.push(DirEntryItem {
                    name,
                    path,
                    is_dir,
                    size,
                    modified,
                });
            }
        }
        self.sort_entries();
        self.apply_filter();
        self.refresh_preview_force();
    }

    fn sort_entries(&mut self) {
        let mode = self.sort_mode;
        self.entries.sort_unstable_by(|a, b| {
            // Directories always first
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| match mode {
                    SortMode::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
                    SortMode::SizeDesc => b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)),
                    SortMode::ModifiedDesc => {
                        b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name))
                    }
                })
        });
    }

    pub fn apply_filter(&mut self) {
        let needle = self.filter_text.to_ascii_lowercase();
        self.filtered_indices.clear();
        for (idx, item) in self.entries.iter().enumerate() {
            if needle.is_empty() || item.name.to_ascii_lowercase().contains(&needle) {
                self.filtered_indices.push(idx);
            }
        }
        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
        } else {
            let cur = self.list_state.selected().unwrap_or(0);
            self.list_state
                .select(Some(cur.min(self.filtered_indices.len() - 1)));
        }
    }

    pub fn cycle_sort(&mut self) {
        self.sort_mode = self.sort_mode.next();
        self.sort_entries();
        self.apply_filter();
        self.sync_preview();
    }

    pub fn selected_entry(&self) -> Option<&DirEntryItem> {
        let idx = self.list_state.selected()?;
        let real_idx = *self.filtered_indices.get(idx)?;
        self.entries.get(real_idx)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_indices.len();
        if len == 0 {
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
        self.list_state.select(Some(next));
        self.sync_preview();
    }

    pub fn select_first(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.list_state.select(Some(0));
            self.sync_preview();
        }
    }

    pub fn select_last(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.list_state.select(Some(self.filtered_indices.len() - 1));
            self.sync_preview();
        }
    }

    pub fn enter_selected(&mut self) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        if entry.is_dir {
            self.current_dir = entry.path;
            self.filter_text.clear();
            self.filter_editing = false;
            self.list_state.select(Some(0));
            self.reload_dir();
        } else {
            self.focus = ViewerFocus::Preview;
            self.sync_preview();
        }
    }

    pub fn go_parent(&mut self) {
        let canon = fs::canonicalize(&self.current_dir).unwrap_or_else(|_| self.current_dir.clone());
        if let Some(parent) = canon.parent() {
            let prev_dir = canon.clone();
            self.current_dir = parent.to_path_buf();
            self.filter_text.clear();
            self.filter_editing = false;
            self.reload_dir();
            // Highlight the directory we just came from
            if let Some(pos) = self
                .filtered_indices
                .iter()
                .position(|&i| self.entries[i].path == prev_dir)
            {
                self.list_state.select(Some(pos));
                self.sync_preview();
            }
        }
    }

    pub fn jump_to_output_dir(&mut self) {
        if self.default_output_dir.is_dir() {
            self.current_dir = self.default_output_dir.clone();
            self.filter_text.clear();
            self.filter_editing = false;
            self.list_state.select(Some(0));
            self.reload_dir();
        }
    }

    pub fn scroll_preview(&mut self, delta: isize) {
        let max_scroll = self.preview_lines.len().saturating_sub(1);
        let cur = self.preview_scroll as isize;
        self.preview_scroll = (cur + delta).clamp(0, max_scroll as isize) as usize;
    }

    pub fn sync_preview(&mut self) {
        let selected = self.selected_entry().cloned();
        match selected {
            Some(item) if !item.is_dir => {
                if self.preview_path.as_ref() != Some(&item.path) {
                    self.load_preview(&item.path, item.size);
                }
            }
            Some(item) if item.is_dir => {
                if self.preview_path.as_ref() != Some(&item.path) {
                    self.load_dir_summary(&item.path);
                }
            }
            _ => {
                self.preview_path = None;
                self.preview_lines.clear();
                self.preview_file_size = 0;
                self.preview_truncated = false;
                self.preview_is_binary = false;
                self.preview_error = None;
                self.preview_scroll = 0;
            }
        }
    }

    pub fn refresh_preview_force(&mut self) {
        self.preview_path = None;
        self.sync_preview();
    }

    fn load_dir_summary(&mut self, path: &Path) {
        self.preview_path = Some(path.to_path_buf());
        self.preview_file_size = 0;
        self.preview_truncated = false;
        self.preview_is_binary = false;
        self.preview_error = None;
        self.preview_scroll = 0;
        self.preview_lines.clear();

        match fs::read_dir(path) {
            Ok(rd) => {
                let mut names: Vec<(bool, String, u64)> = Vec::new();
                for e in rd.flatten() {
                    let meta = e.metadata().ok();
                    let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                    names.push((is_dir, e.file_name().to_string_lossy().into_owned(), size));
                }
                names.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                self.preview_lines
                    .push(format!("Directory: {} ({} entries)", path.display(), names.len()));
                self.preview_lines.push("Press Enter or → to open directory.".into());
                self.preview_lines.push(String::new());
                for (is_dir, name, size) in names.into_iter().take(200) {
                    if is_dir {
                        self.preview_lines.push(format!("  [DIR]  {name}/"));
                    } else {
                        self.preview_lines
                            .push(format!("  {:>6}  {name}", format_bytes(size)));
                    }
                }
            }
            Err(e) => {
                self.preview_error = Some(format!("Cannot read directory: {e}"));
            }
        }
    }

    fn load_preview(&mut self, path: &Path, size: u64) {
        self.preview_path = Some(path.to_path_buf());
        self.preview_file_size = size;
        self.preview_truncated = size > PREVIEW_MAX_BYTES;
        self.preview_is_binary = false;
        self.preview_error = None;
        self.preview_scroll = 0;
        self.preview_lines.clear();

        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                self.preview_error = Some(format!("Cannot open file: {e}"));
                return;
            }
        };

        let mut limited = file.take(PREVIEW_MAX_BYTES);
        let mut raw = Vec::with_capacity((size.min(PREVIEW_MAX_BYTES)) as usize);
        if let Err(e) = limited.read_to_end(&mut raw) {
            self.preview_error = Some(format!("Read error: {e}"));
            return;
        }

        // Quick binary detection in first 512 bytes
        let probe = &raw[..raw.len().min(512)];
        if probe.contains(&0u8) {
            self.preview_is_binary = true;
            return;
        }

        let reader = BufReader::new(&raw[..]);
        for line_res in reader.lines().take(PREVIEW_MAX_LINES) {
            match line_res {
                Ok(l) => self.preview_lines.push(l),
                Err(_) => {
                    // Fallback to lossy UTF-8 decoding for Latin-1/Windows-1252 files
                    self.preview_lines.clear();
                    let text = String::from_utf8_lossy(&raw);
                    for l in text.lines().take(PREVIEW_MAX_LINES) {
                        self.preview_lines.push(l.to_owned());
                    }
                    break;
                }
            }
        }

        if self.preview_lines.len() >= PREVIEW_MAX_LINES {
            self.preview_truncated = true;
        }
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
            .split(area);

        self.render_file_list(f, cols[0]);
        self.render_preview(f, cols[1]);
    }

    fn render_file_list(&mut self, f: &mut Frame, area: Rect) {
        let chunks = if self.filter_editing || !self.filter_text.is_empty() {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(3)])
                .split(area)
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(0), Constraint::Min(3)])
                .split(area)
        };

        if chunks[0].height > 0 {
            let filter_border = if self.filter_editing {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let cursor = if self.filter_editing { "█" } else { "" };
            let filter_widget = Paragraph::new(Line::from(vec![
                Span::styled("/ ", Style::default().fg(Color::Cyan)),
                Span::styled(&self.filter_text, Style::default().fg(Color::White)),
                Span::styled(cursor, Style::default().fg(Color::Yellow)),
            ]))
            .block(
                Block::default()
                    .title(" Filter (Esc to clear) ")
                    .borders(Borders::ALL)
                    .border_style(filter_border),
            );
            f.render_widget(filter_widget, chunks[0]);
        }

        let dir_display = compact_path(&self.current_dir);
        let count_str = if self.filtered_indices.len() == self.entries.len() {
            format!("{}", self.entries.len())
        } else {
            format!("{}/{}", self.filtered_indices.len(), self.entries.len())
        };
        let title = if chunks[1].width >= 42 {
            format!(
                " {} ({} | Sort: {}) ",
                dir_display,
                count_str,
                self.sort_mode.label()
            )
        } else {
            format!(
                " {} ({}) [{}] ",
                truncate_str(&dir_display, 14),
                count_str,
                self.sort_mode.label()
            )
        };
        let border_style = if self.focus == ViewerFocus::FileList {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        let list_width = chunks[1].width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = self
            .filtered_indices
            .iter()
            .map(|&idx| {
                let item = &self.entries[idx];
                if item.is_dir {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            "DIR  ",
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{}/", item.name),
                            Style::default()
                                .fg(Color::LightCyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]))
                } else {
                    let size_str = format!("{:>6}", format_bytes(item.size));
                    let name_style = file_color_style(&item.name);
                    let max_name = list_width.saturating_sub(9);
                    let display_name = truncate_str(&item.name, max_name);
                    ListItem::new(Line::from(vec![
                        Span::styled(size_str, Style::default().fg(Color::DarkGray)),
                        Span::raw("  "),
                        Span::styled(display_name, name_style),
                    ]))
                }
            })
            .collect();

        let list = List::new(items)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(border_style),
            )
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▸ ");

        f.render_stateful_widget(list, chunks[1], &mut self.list_state);
    }

    fn render_preview(&mut self, f: &mut Frame, area: Rect) {
        let border_style = if self.focus == ViewerFocus::Preview {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        let file_name = self
            .preview_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "No selection".into());

        let is_tsv = file_name.ends_with(".tsv");
        let is_md = file_name.ends_with(".md");

        let title = if self.preview_is_binary {
            format!(" Preview: {} ({}) [Binary] ", file_name, format_bytes(self.preview_file_size))
        } else if self.preview_truncated {
            format!(
                " Preview: {} ({} | showing first {} lines, L{}) ",
                file_name,
                format_bytes(self.preview_file_size),
                self.preview_lines.len(),
                self.preview_scroll + 1
            )
        } else if self.preview_file_size > 0 {
            format!(
                " Preview: {} ({} | {} lines, L{}) ",
                file_name,
                format_bytes(self.preview_file_size),
                self.preview_lines.len(),
                self.preview_scroll + 1
            )
        } else {
            format!(" Preview: {} ", file_name)
        };

        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border_style);

        let inner_height = area.height.saturating_sub(2) as usize;
        if let Some(ref err) = self.preview_error {
            let p = Paragraph::new(Line::from(Span::styled(
                err.as_str(),
                Style::default().fg(Color::LightRed),
            )))
            .block(block);
            f.render_widget(p, area);
            return;
        }

        if self.preview_is_binary {
            let p = Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  [Binary file — text preview disabled]",
                    Style::default().fg(Color::Yellow),
                )),
            ])
            .block(block);
            f.render_widget(p, area);
            return;
        }

        if self.preview_lines.is_empty() {
            let p = Paragraph::new(Line::from(Span::styled(
                "  (empty file)",
                Style::default().fg(Color::DarkGray),
            )))
            .block(block);
            f.render_widget(p, area);
            return;
        }

        let max_scroll = self.preview_lines.len().saturating_sub(inner_height.max(1));
        if self.preview_scroll > max_scroll {
            self.preview_scroll = max_scroll;
        }

        let lines: Vec<Line> = self
            .preview_lines
            .iter()
            .enumerate()
            .skip(self.preview_scroll)
            .take(inner_height.max(1))
            .map(|(idx, text)| {
                let ln = Span::styled(
                    format!("{:>5} │ ", idx + 1),
                    Style::default().fg(Color::DarkGray),
                );
                if is_tsv {
                    let mut parts = text.split('\t');
                    let col1 = parts.next().unwrap_or("");
                    let col2 = parts.next();
                    let mut spans = vec![ln, Span::styled(col1, Style::default().fg(Color::LightCyan))];
                    if let Some(c2) = col2 {
                        spans.push(Span::styled("  →  ", Style::default().fg(Color::DarkGray)));
                        spans.push(Span::styled(c2, Style::default().fg(Color::Gray)));
                    }
                    Line::from(spans)
                } else if is_md && text.starts_with('#') {
                    Line::from(vec![
                        ln,
                        Span::styled(
                            text.as_str(),
                            Style::default()
                                .fg(Color::LightYellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ])
                } else if text.starts_with("http://") || text.starts_with("https://") {
                    Line::from(vec![
                        ln,
                        Span::styled(text.as_str(), Style::default().fg(Color::LightCyan)),
                    ])
                } else {
                    Line::from(vec![
                        ln,
                        Span::styled(text.as_str(), Style::default().fg(Color::White)),
                    ])
                }
            })
            .collect();

        let p = Paragraph::new(lines).block(block);
        f.render_widget(p, area);
    }
}

fn file_color_style(name: &str) -> Style {
    if name.ends_with(".tsv") {
        Style::default().fg(Color::LightGreen)
    } else if name.ends_with(".md") {
        Style::default().fg(Color::LightYellow)
    } else if name.ends_with(".rs") || name.ends_with(".toml") {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::White)
    }
}

fn compact_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.len() <= 32 {
        return s.into_owned();
    }
    if let Some(name) = p.file_name() {
        return format!("…/{}", name.to_string_lossy());
    }
    s.into_owned()
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars < 4 {
        return s.chars().take(max_chars).collect();
    }
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

pub fn format_bytes(b: u64) -> String {
    if b >= 1024 * 1024 * 1024 {
        format!("{:.1}G", b as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024 * 1024 {
        format!("{:.1}M", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1}K", b as f64 / 1024.0)
    } else {
        format!("{b}B")
    }
}
