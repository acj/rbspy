//! Interactive flamegraph viewer for the terminal, used by `rbspy view` and
//! `rbspy record --view`.
//!
//! The root is drawn at the top and callees below it, like the SVG flamegraph. `TreeBuilder` merges
//! stack traces into a `Tree`, `Viewer` holds the UI state and turns it into styled lines, and `run`
//! connects a `Viewer` to a real terminal.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use anyhow::{bail, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor};
use crossterm::style::{ResetColor, SetForegroundColor};
use crossterm::terminal::{self, BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::terminal::{DisableLineWrap, EnableLineWrap};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::core::types::StackFrame;

const HELP: &str = "arrows/hjkl select  enter/+ zoom in  -/esc/backspace zoom out  0 reset  q quit";
const HEADER_LINES: usize = 1;
const FOOTER_LINES: usize = 4;
/// How many callers to keep on screen above the frame that we're zoomed in on.
const CONTEXT_ROWS: usize = 2;
/// Warm colors from the 256-color palette. All of them are readable behind black text.
const PALETTE: [u8; 12] = [172, 173, 178, 179, 202, 208, 209, 214, 215, 216, 220, 221];

type NodeId = usize;
const ROOT: NodeId = 0;

/// A frame, merged across every trace that reached it through the same callers.
struct Node {
    name: String,
    location: String,
    parent: NodeId,
    children: Vec<NodeId>,
    depth: usize,
    /// Horizontal position, in samples from the left edge of the graph.
    start: u64,
    /// Samples in this frame and its callees.
    total: u64,
    /// Samples in this frame alone.
    self_: u64,
}

impl Node {
    fn end(&self) -> u64 {
        self.start + self.total
    }

    fn label(&self) -> String {
        if self.location.is_empty() {
            self.name.clone()
        } else {
            format!("{} - {}", self.name, self.location)
        }
    }
}

/// Merges stack traces as they arrive, so that a long recording only takes up as much memory as
/// the number of distinct stacks.
pub(crate) struct TreeBuilder {
    nodes: Vec<Node>,
    /// An id for each distinct frame that we've seen
    frames: HashMap<StackFrame, usize>,
    /// Frames that are displayed the same way share an id
    labels: HashMap<String, usize>,
    /// Finds a node from its parent and its frame id
    children: HashMap<(NodeId, usize), NodeId>,
}

impl Default for TreeBuilder {
    fn default() -> Self {
        let root = Node {
            name: "all".to_string(),
            location: String::new(),
            parent: ROOT,
            children: vec![],
            depth: 0,
            start: 0,
            total: 0,
            self_: 0,
        };
        TreeBuilder {
            nodes: vec![root],
            frames: HashMap::new(),
            labels: HashMap::new(),
            children: HashMap::new(),
        }
    }
}

impl TreeBuilder {
    pub(crate) fn record(&mut self, stack: &[StackFrame]) {
        if stack.is_empty() {
            return;
        }
        let mut current = ROOT;
        self.nodes[ROOT].total += 1;
        for frame in stack.iter().rev() {
            current = self.child(current, frame);
            self.nodes[current].total += 1;
        }
        self.nodes[current].self_ += 1;
    }

    fn child(&mut self, parent: NodeId, frame: &StackFrame) -> NodeId {
        let frame_id = match self.frames.get(frame) {
            Some(&id) => id,
            None => {
                let next_id = self.labels.len();
                let id = *self.labels.entry(frame.to_string()).or_insert(next_id);
                self.frames.insert(frame.clone(), id);
                id
            }
        };
        if let Some(&node) = self.children.get(&(parent, frame_id)) {
            return node;
        }

        let node = self.nodes.len();
        let location = match frame.lineno {
            Some(lineno) => format!("{}:{}", frame.path(), lineno),
            None => frame.path().to_string(),
        };
        self.nodes.push(Node {
            name: printable(&frame.name),
            location: printable(&location),
            parent,
            children: vec![],
            depth: self.nodes[parent].depth + 1,
            start: 0,
            total: 0,
            self_: 0,
        });
        self.nodes[parent].children.push(node);
        self.children.insert((parent, frame_id), node);
        node
    }

    fn build(self) -> Tree {
        let mut nodes = self.nodes;
        // Lay out siblings alphabetically, so the same profile always looks the same
        for id in 0..nodes.len() {
            let mut children = std::mem::take(&mut nodes[id].children);
            children.sort_by(|&a, &b| {
                let key = |n: NodeId| (&nodes[n].name, &nodes[n].location);
                key(a).cmp(&key(b))
            });
            let mut start = nodes[id].start;
            for &child in &children {
                nodes[child].start = start;
                start += nodes[child].total;
            }
            nodes[id].children = children;
        }
        Tree { nodes }
    }
}

/// Frames in an arena. Parents always come before their children.
struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    fn is_ancestor(&self, ancestor: NodeId, mut node: NodeId) -> bool {
        while self.nodes[node].depth > self.nodes[ancestor].depth {
            node = self.nodes[node].parent;
        }
        node == ancestor
    }
}

/// Ruby method names can contain anything, including terminal escape sequences.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Plain,
    Bold,
    Selected,
    /// A caller of the frame that we're zoomed in on
    Caller,
    Frame(u8),
}

type Line = Vec<(String, Style)>;

/// The columns `x0..x1` that a frame occupies on screen
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    node: NodeId,
    x0: usize,
    x1: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Continue,
    Quit,
}

struct Viewer {
    tree: Tree,
    title: String,
    width: usize,
    height: usize,
    selected: NodeId,
    /// Zoomed frames, outermost first. Each is an ancestor of the next, and the first is `ROOT`.
    zooms: Vec<NodeId>,
    /// Depth of the first row on screen
    scroll: usize,
    /// The child we last came up from, so that moving up and then down returns to it
    last_child: HashMap<NodeId, NodeId>,
}

impl Viewer {
    fn new(tree: Tree, title: &str, width: usize, height: usize) -> Viewer {
        Viewer {
            tree,
            title: printable(title),
            width,
            height,
            selected: ROOT,
            zooms: vec![ROOT],
            scroll: 0,
            last_child: HashMap::new(),
        }
    }

    fn zoom(&self) -> NodeId {
        *self.zooms.last().expect("the root is always zoomed")
    }

    fn graph_height(&self) -> usize {
        self.height
            .saturating_sub(HEADER_LINES + FOOTER_LINES)
            .max(1)
    }

    fn resize(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
        self.scroll_to_selected();
    }

    fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') => Action::Quit,
                _ => Action::Continue,
            };
        }
        match key.code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Up | KeyCode::Char('k') => self.select_caller(),
            KeyCode::Down | KeyCode::Char('j') => self.select_callee(),
            KeyCode::Left | KeyCode::Char('h') => self.select_left(),
            KeyCode::Right | KeyCode::Char('l') => self.select_right(),
            KeyCode::Enter | KeyCode::Char('+') | KeyCode::Char('=') => self.zoom_in(),
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('-') => self.zoom_out(),
            KeyCode::Char('0') => self.reset_zoom(),
            _ => {}
        }
        Action::Continue
    }

    fn select(&mut self, node: NodeId) {
        self.selected = node;
        self.scroll_to_selected();
    }

    fn select_caller(&mut self) {
        if self.selected == ROOT {
            return;
        }
        let parent = self.tree.nodes[self.selected].parent;
        self.last_child.insert(parent, self.selected);
        self.select(parent);
    }

    fn select_callee(&mut self) {
        let nodes = &self.tree.nodes;
        let zoom = self.zoom();
        let next = if nodes[self.selected].depth < nodes[zoom].depth {
            // Only the path to the zoomed frame is on screen here
            let mut node = zoom;
            while nodes[node].parent != self.selected {
                node = nodes[node].parent;
            }
            Some(node)
        } else {
            self.last_child.get(&self.selected).copied().or_else(|| {
                let children = nodes[self.selected].children.iter().copied();
                // Prefer the leftmost child when there's a tie
                children.rev().max_by_key(|&child| nodes[child].total)
            })
        };
        if let Some(next) = next {
            self.select(next);
        }
    }

    fn select_left(&mut self) {
        let start = self.tree.nodes[self.selected].start;
        let row = self.visible_row(self.tree.nodes[self.selected].depth);
        let next = row
            .iter()
            .rev()
            .find(|b| self.tree.nodes[b.node].start < start);
        if let Some(block) = next {
            self.select(block.node);
        }
    }

    fn select_right(&mut self) {
        let start = self.tree.nodes[self.selected].start;
        let row = self.visible_row(self.tree.nodes[self.selected].depth);
        let next = row.iter().find(|b| self.tree.nodes[b.node].start > start);
        if let Some(block) = next {
            self.select(block.node);
        }
    }

    fn zoom_in(&mut self) {
        // The selected frame can be a caller of the zoomed frame, so drop any deeper zooms
        let (tree, selected) = (&self.tree, self.selected);
        self.zooms
            .retain(|&zoom| zoom != selected && tree.is_ancestor(zoom, selected));
        self.zooms.push(selected);
        self.scroll_to_zoom();
    }

    fn zoom_out(&mut self) {
        if self.zooms.len() > 1 {
            self.zooms.pop();
            self.scroll_to_zoom();
        }
    }

    fn reset_zoom(&mut self) {
        self.zooms.truncate(1);
        self.scroll_to_zoom();
    }

    fn scroll_to_zoom(&mut self) {
        self.scroll = self.tree.nodes[self.zoom()]
            .depth
            .saturating_sub(CONTEXT_ROWS);
        self.scroll_to_selected();
    }

    fn scroll_to_selected(&mut self) {
        let depth = self.tree.nodes[self.selected].depth;
        let lowest = (depth + 1).saturating_sub(self.graph_height());
        self.scroll = self.scroll.clamp(lowest, depth);
    }

    /// Place a frame on screen. Frames that are too narrow to see have `x0 == x1`.
    fn block(&self, node: NodeId) -> Block {
        let zoom = &self.tree.nodes[self.zoom()];
        let column =
            |sample: u64| ((sample - zoom.start) * self.width as u64 / zoom.total) as usize;
        let n = &self.tree.nodes[node];
        if n.depth < zoom.depth {
            return Block {
                node,
                x0: 0,
                x1: self.width,
            };
        }
        Block {
            node,
            x0: column(n.start),
            x1: column(n.end()),
        }
    }

    /// Rows of frames that are wide enough to see, for the depths `first..last`.
    fn visible_rows(&self, first: usize, last: usize) -> Vec<Vec<Block>> {
        let nodes = &self.tree.nodes;
        let mut rows = Vec::new();

        let mut callers = Vec::new();
        let mut node = self.zoom();
        while node != ROOT {
            node = nodes[node].parent;
            callers.push(node);
        }
        for &caller in callers.iter().rev() {
            rows.push(vec![self.block(caller)]);
        }

        let mut row = vec![self.block(self.zoom())];
        while rows.len() < last && !row.is_empty() {
            // The callees of a frame that's too narrow to see are too narrow as well
            let next = row
                .iter()
                .flat_map(|b| &nodes[b.node].children)
                .map(|&child| self.block(child))
                .filter(|b| b.x0 < b.x1)
                .collect();
            rows.push(std::mem::replace(&mut row, next));
        }

        rows.truncate(last);
        rows.drain(..first.min(rows.len()));
        rows
    }

    fn visible_row(&self, depth: usize) -> Vec<Block> {
        self.visible_rows(depth, depth + 1)
            .pop()
            .unwrap_or_default()
    }

    /// Draw the whole screen: exactly `height` lines that are each `width` columns wide.
    fn render(&self) -> Vec<Line> {
        let selected = &self.tree.nodes[self.selected];
        let zoom = &self.tree.nodes[self.zoom()];
        let all = self.tree.nodes[ROOT].total;
        let percent = |samples: u64, of: u64| 100.0 * samples as f64 / of as f64;

        let mut header = format!("{} | {} samples", self.title, all);
        if self.zoom() != ROOT {
            header += &format!(
                " | zoomed to {} ({:.1}%)",
                zoom.name,
                percent(zoom.total, all)
            );
        }
        let mut lines = vec![self.text(&header, Style::Bold)];

        let graph_height = self.graph_height();
        let rows = self.visible_rows(self.scroll, self.scroll + graph_height);
        for i in 0..graph_height {
            let row = rows.get(i).cloned().unwrap_or_default();
            lines.push(self.render_row(row, self.scroll + i));
        }

        let mut stats = format!(
            "{} samples, {:.1}% of all",
            selected.total,
            percent(selected.total, all)
        );
        if self.zoom() != ROOT && selected.depth >= zoom.depth {
            stats += &format!(", {:.1}% of zoom", percent(selected.total, zoom.total));
        }
        stats += &format!(
            " | self: {} samples, {:.1}% of all",
            selected.self_,
            percent(selected.self_, all)
        );
        lines.push(self.text(&selected.name, Style::Bold));
        lines.push(self.text(&keep_end(&selected.location, self.width), Style::Plain));
        lines.push(self.text(&stats, Style::Plain));
        lines.push(self.text(HELP, Style::Plain));

        lines.truncate(self.height);
        lines
    }

    fn text(&self, s: &str, style: Style) -> Line {
        vec![(fit(s, self.width), style)]
    }

    fn render_row(&self, mut row: Vec<Block>, depth: usize) -> Line {
        // Always give the selected frame a column, even if it's too narrow to see otherwise
        if self.tree.nodes[self.selected].depth == depth {
            let mut block = self.block(self.selected);
            if block.x0 == block.x1 && self.width > 0 {
                block.x1 += 1;
                let i = row.partition_point(|b| b.x0 < block.x0);
                if let Some(next) = row.get_mut(i).filter(|b| b.x0 == block.x0) {
                    next.x0 += 1;
                }
                row.insert(i, block);
            }
        }

        let zoom_depth = self.tree.nodes[self.zoom()].depth;
        let mut line = Line::new();
        let mut x = 0;
        for block in row.iter().filter(|b| b.x0 < b.x1) {
            let node = &self.tree.nodes[block.node];
            let style = if block.node == self.selected {
                Style::Selected
            } else if depth < zoom_depth {
                Style::Caller
            } else {
                Style::Frame(color(&node.name))
            };
            line.push((" ".repeat(block.x0 - x), Style::Plain));
            // The bar separates neighbors that have the same color
            let text = format!("▏{}", node.label());
            line.push((fit(&text, block.x1 - block.x0), style));
            x = block.x1;
        }
        line.push((" ".repeat(self.width - x), Style::Plain));
        line
    }
}

fn color(name: &str) -> u8 {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    PALETTE[(hasher.finish() % PALETTE.len() as u64) as usize]
}

/// Truncate or pad `s` to exactly `width` columns
fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out + &" ".repeat(width - used)
}

/// Drop the start of `s` if it's too wide. The end of a path is the useful part.
fn keep_end(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut used = 1; // for the ellipsis
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        used += c.width().unwrap_or(0);
        if used > width {
            break;
        }
        start = i;
    }
    format!("…{}", &s[start..])
}

fn paint(out: &mut impl Write, lines: &[Line]) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    for (y, line) in lines.iter().enumerate() {
        queue!(out, cursor::MoveTo(0, y as u16))?;
        for (text, style) in line {
            let colors = |fg, bg| {
                (
                    SetForegroundColor(Color::AnsiValue(fg)),
                    SetBackgroundColor(Color::AnsiValue(bg)),
                )
            };
            match *style {
                Style::Plain => {}
                Style::Bold => queue!(out, SetAttribute(Attribute::Bold))?,
                Style::Selected => queue!(
                    out,
                    SetAttribute(Attribute::Bold),
                    SetAttribute(Attribute::Reverse)
                )?,
                Style::Caller => {
                    let (fg, bg) = colors(252, 238);
                    queue!(out, fg, bg)?
                }
                Style::Frame(color) => {
                    let (fg, bg) = colors(16, color);
                    queue!(out, fg, bg)?
                }
            }
            queue!(out, Print(text), ResetColor, SetAttribute(Attribute::Reset))?;
        }
    }
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

/// Puts the terminal back to normal when dropped, including on errors and panics
struct TerminalGuard;

impl TerminalGuard {
    fn new() -> io::Result<TerminalGuard> {
        terminal::enable_raw_mode()?;
        let guard = TerminalGuard;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            DisableLineWrap,
            cursor::Hide
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            cursor::Show,
            EnableLineWrap,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

/// Show the recorded traces in the terminal until the user quits
pub(crate) fn run(builder: TreeBuilder, title: &str) -> Result<()> {
    let tree = builder.build();
    if tree.nodes[ROOT].total == 0 {
        bail!("There are no stack traces in {}", title);
    }
    if !io::stdout().is_terminal() {
        bail!("The flamegraph viewer needs a terminal. To write to a file, use `rbspy report`");
    }

    let (width, height) = terminal::size()?;
    let mut viewer = Viewer::new(tree, title, width.into(), height.into());
    let _guard = TerminalGuard::new()?;
    // Ignore anything that was typed before there was a viewer to see, like a `q` that was meant
    // for the program being recorded
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    let mut out = io::BufWriter::new(io::stdout());
    loop {
        paint(&mut out, &viewer.render())?;
        match event::read()? {
            // Windows also reports key releases
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if viewer.handle_key(key) == Action::Quit {
                    return Ok(());
                }
            }
            Event::Resize(width, height) => viewer.resize(width.into(), height.into()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::StackTrace;

    fn tree(traces: &[StackTrace]) -> Tree {
        let mut builder = TreeBuilder::default();
        for trace in traces {
            builder.record(&trace.trace);
        }
        builder.build()
    }

    /// Build traces from lines like `main;work;sleep 3`, outermost frame first
    fn traces(stacks: &[(&str, usize)]) -> Vec<StackTrace> {
        let mut traces = vec![];
        for (stack, count) in stacks {
            let frames = stack.split(';').rev().map(|name| StackFrame {
                name: name.to_string(),
                relative_path: format!("{}.rb", name),
                absolute_path: None,
                lineno: Some(1),
            });
            let trace = StackTrace {
                trace: frames.collect(),
                ..StackTrace::new_empty()
            };
            traces.extend(std::iter::repeat_n(trace, *count));
        }
        traces
    }

    fn viewer(stacks: &[(&str, usize)], width: usize, height: usize) -> Viewer {
        Viewer::new(tree(&traces(stacks)), "test", width, height)
    }

    fn example() -> Viewer {
        viewer(
            &[
                ("main;a;x", 20),
                ("main;a;y", 30),
                ("main;b;z", 40),
                ("main", 10),
            ],
            100,
            12,
        )
    }

    fn press(viewer: &mut Viewer, keys: &str) {
        for c in keys.chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            assert_eq!(viewer.handle_key(key), Action::Continue);
        }
    }

    fn selected(viewer: &Viewer) -> &str {
        &viewer.tree.nodes[viewer.selected].name
    }

    fn zoomed(viewer: &Viewer) -> &str {
        &viewer.tree.nodes[viewer.zoom()].name
    }

    fn screen(viewer: &Viewer) -> Vec<String> {
        let lines = viewer.render();
        assert_eq!(lines.len(), viewer.height);
        let text: Vec<String> = lines
            .iter()
            .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
            .collect();
        for line in &text {
            assert_eq!(line.width(), viewer.width, "wrong width: {:?}", line);
        }
        text
    }

    /// Names and columns of the frames at a depth
    fn row(viewer: &Viewer, depth: usize) -> Vec<(&str, usize, usize)> {
        viewer
            .visible_row(depth)
            .iter()
            .map(|b| (viewer.tree.nodes[b.node].name.as_str(), b.x0, b.x1))
            .collect()
    }

    #[test]
    fn test_tree_merges_traces() {
        let v = example();
        let counts: Vec<_> = v
            .tree
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), n.total, n.self_))
            .collect();
        assert_eq!(
            counts,
            [
                ("all", 100, 0),
                ("main", 100, 10),
                ("a", 50, 0),
                ("x", 20, 20),
                ("y", 30, 30),
                ("b", 40, 0),
                ("z", 40, 40),
            ]
        );
    }

    #[test]
    fn test_tree_keeps_recursive_calls_and_line_numbers_apart() {
        let mut traces = traces(&[("f;f;f", 1), ("f;f", 1)]);
        assert_eq!(tree(&traces).nodes.len(), 4);
        traces[1].trace[0].lineno = Some(2);
        assert_eq!(tree(&traces).nodes.len(), 5);
    }

    #[test]
    fn test_tree_merges_frames_that_look_the_same() {
        let mut traces = traces(&[("f", 2)]);
        for (trace, relative_path) in traces.iter_mut().zip(["f.rb", "./f.rb"]) {
            trace.trace[0].relative_path = relative_path.to_string();
            trace.trace[0].absolute_path = Some("/f.rb".to_string());
        }
        assert_eq!(tree(&traces).nodes.len(), 2);
    }

    #[test]
    fn test_layout() {
        let v = example();
        assert_eq!(row(&v, 1), [("main", 0, 100)]);
        assert_eq!(row(&v, 2), [("a", 0, 50), ("b", 50, 90)]);
        assert_eq!(row(&v, 3), [("x", 0, 20), ("y", 20, 50), ("z", 50, 90)]);
        assert_eq!(row(&v, 4), []);
    }

    #[test]
    fn test_selection() {
        let mut v = example();
        press(&mut v, "jj");
        assert_eq!(selected(&v), "a", "moves to the widest callee");
        press(&mut v, "j");
        assert_eq!(selected(&v), "y");
        press(&mut v, "l");
        assert_eq!(selected(&v), "z", "crosses over to another caller's callee");
        press(&mut v, "l");
        assert_eq!(selected(&v), "z", "stops at the edge");
        press(&mut v, "hh");
        assert_eq!(selected(&v), "x");
        press(&mut v, "kj");
        assert_eq!(selected(&v), "x", "returns to where it came from");
        press(&mut v, "jkkkkkk");
        assert_eq!(selected(&v), "all");
        press(&mut v, "j");
        assert_eq!(selected(&v), "main");
    }

    #[test]
    fn test_zoom() {
        let mut v = example();
        press(&mut v, "jj+");
        assert_eq!(zoomed(&v), "a");
        assert_eq!(row(&v, 1), [("main", 0, 100)]);
        assert_eq!(row(&v, 2), [("a", 0, 100)]);
        assert_eq!(row(&v, 3), [("x", 0, 40), ("y", 40, 100)]);

        press(&mut v, "jl");
        assert_eq!(selected(&v), "y", "can't leave the zoomed frame sideways");
        press(&mut v, "+");
        assert_eq!(zoomed(&v), "y");
        press(&mut v, "-");
        assert_eq!((zoomed(&v), selected(&v)), ("a", "y"));
        press(&mut v, "--");
        assert_eq!((zoomed(&v), selected(&v)), ("all", "y"));

        press(&mut v, "+0");
        assert_eq!(zoomed(&v), "all");
    }

    #[test]
    fn test_zoom_out_keys() {
        for code in [KeyCode::Esc, KeyCode::Backspace, KeyCode::Char('-')] {
            let mut v = example();
            press(&mut v, "jj+");
            assert_eq!(zoomed(&v), "a");
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            assert_eq!(v.handle_key(key), Action::Continue);
            assert_eq!(zoomed(&v), "all");
            // There's nothing left to zoom out of, but the viewer stays open
            assert_eq!(v.handle_key(key), Action::Continue);
        }
    }

    #[test]
    fn test_zoom_to_caller() {
        let mut v = example();
        press(&mut v, "jj+j+");
        assert_eq!(zoomed(&v), "y");
        press(&mut v, "kkk");
        assert_eq!(selected(&v), "all");
        press(&mut v, "j");
        assert_eq!(selected(&v), "main");
        press(&mut v, "+");
        assert_eq!(zoomed(&v), "main");
        press(&mut v, "+-");
        assert_eq!(zoomed(&v), "all", "zooming twice is the same as once");
    }

    #[test]
    fn test_narrow_frames() {
        // Ten columns for 1000 samples, so `b` is too narrow to see
        let mut v = viewer(&[("a", 500), ("b", 1), ("c", 499)], 10, 10);
        assert_eq!(row(&v, 1), [("a", 0, 5), ("c", 5, 10)]);
        press(&mut v, "jl");
        assert_eq!(selected(&v), "c");

        v.select(2);
        assert_eq!(selected(&v), "b");
        let line = v.render_row(v.visible_row(1), 1);
        let widths: Vec<_> = line
            .iter()
            .filter(|(text, _)| !text.is_empty())
            .map(|(text, style)| (text.width(), *style == Style::Selected))
            .collect();
        assert_eq!(widths, [(5, false), (1, true), (4, false)]);

        press(&mut v, "+");
        assert_eq!(row(&v, 1), [("b", 0, 10)]);
        press(&mut v, "-l");
        assert_eq!(selected(&v), "c");
    }

    #[test]
    fn test_render() {
        let mut v = example();
        press(&mut v, "jjl");
        let lines = screen(&v);
        assert!(lines[0].starts_with("test | 100 samples "));
        assert!(lines[1].starts_with("▏all "));
        assert!(lines[3].starts_with("▏a - a.rb:1 "));
        assert_eq!(lines[3].chars().nth(50), Some('▏'));
        assert!(lines[8].starts_with("b "));
        assert!(lines[9].starts_with("b.rb:1 "));
        assert!(
            lines[10].starts_with("40 samples, 40.0% of all | self: 0 samples, 0.0% of all"),
            "{}",
            lines[10]
        );
        press(&mut v, "+j");
        let lines = screen(&v);
        assert!(lines[0].contains("zoomed to b (40.0%)"));
        assert!(lines[10].contains("100.0% of zoom"));
    }

    #[test]
    fn test_scrolls_deep_stacks() {
        let stack = (0..50).map(|i| format!("f{}", i)).collect::<Vec<_>>();
        let mut v = viewer(&[(&stack.join(";"), 1)], 80, 15);
        press(&mut v, &"j".repeat(50));
        assert_eq!(selected(&v), "f49");
        assert!(screen(&v)[10].starts_with("▏f49 "));
        press(&mut v, &"k".repeat(20));
        assert!(screen(&v)[1].starts_with("▏f29 "));
        press(&mut v, "+");
        assert!(screen(&v)[3].starts_with("▏f29 "));
        v.resize(80, 8);
        assert!(screen(&v)[3].starts_with("▏f29 "));
        press(&mut v, "0");
        assert!(screen(&v).iter().any(|line| line.starts_with("▏f29 ")));
    }

    #[test]
    fn test_any_terminal_size() {
        for width in 0..30 {
            for height in 0..12 {
                let mut v = example();
                v.resize(width, height);
                for key in "jjjl+khl-j0".chars() {
                    press(&mut v, &key.to_string());
                    screen(&v);
                }
            }
        }
    }

    #[test]
    fn test_unusual_names() {
        let mut v = viewer(&[("メソッド;évil\x1b[2J\n", 1)], 14, 10);
        let lines = screen(&v);
        assert!(lines[2].starts_with("▏メソッド"));
        assert!(!lines.concat().contains(|c: char| c.is_control()));
        press(&mut v, "jj");
        screen(&v);
    }

    #[test]
    fn test_keep_end() {
        assert_eq!(keep_end("lib/a.rb:1", 10), "lib/a.rb:1");
        assert_eq!(keep_end("lib/a.rb:1", 7), "…a.rb:1");
    }

    #[test]
    fn test_quit() {
        let mut v = example();
        let q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(v.handle_key(q), Action::Quit);
        assert_eq!(v.handle_key(ctrl_c), Action::Quit);
    }
}
