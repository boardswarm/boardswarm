use std::{num::ParseIntError, str::FromStr};

use boardswarm_client::{
    client::Boardswarm,
    device::{Device, DeviceBuilder, DeviceConsole},
};
use boardswarm_protocol::{Item, ItemType};
use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Rect, Size},
    style::{Color, Style},
    text::Span,
    widgets::{Block, Borders, List, ListState, Paragraph},
};
use thiserror::Error;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use tokio_util::io::ReaderStream;

use crate::{DeviceConsoleArgs, ui_term};

/// Prefix for the UI's own key bindings (^a)
const ESCAPE: u8 = 0x01;

const DEFAULT_SIZE: Size = Size {
    width: 80,
    height: 24,
};

#[derive(Clone, Debug, PartialEq)]
pub enum TerminalSizeSetting {
    Fixed(Size),
    Auto,
}

#[derive(Debug, PartialEq, Error)]
pub enum TerminalSizeSettingError {
    #[error("unable to parse terminal setting format")]
    ParseError,
    #[error("invalid size, width and height should greater than 0")]
    InvalidSizeError,
}

impl From<ParseIntError> for TerminalSizeSettingError {
    fn from(_: ParseIntError) -> Self {
        TerminalSizeSettingError::ParseError
    }
}

impl FromStr for TerminalSizeSetting {
    type Err = TerminalSizeSettingError;

    fn from_str(fmt: &str) -> Result<Self, Self::Err> {
        if fmt == "auto" {
            return Ok(TerminalSizeSetting::Auto);
        }

        // Try to parse terminal size format to get width and height
        let (w, h) = fmt
            .split_once('x')
            .ok_or(TerminalSizeSettingError::ParseError)?;

        // Try to convert the tuple values into u16
        let width = w.parse::<u16>()?;
        let height = h.parse::<u16>()?;

        if width == 0 || height == 0 {
            return Err(TerminalSizeSettingError::InvalidSizeError);
        }

        Ok(TerminalSizeSetting::Fixed(Size { width, height }))
    }
}

impl TerminalSizeSetting {
    fn resolve(&self, area: Size) -> Size {
        match self {
            TerminalSizeSetting::Fixed(size) => *size,
            TerminalSizeSetting::Auto => area,
        }
    }
}

enum Action {
    Quit,
    SwitchDevice,
}

/// Keys that act on the UI when they follow ^a
const KEY_BINDINGS: &[u8] = b"qsofrkj0\r\n";

#[derive(Debug, PartialEq)]
enum Input {
    /// Bytes to pass to the console
    Console(Vec<u8>),
    /// A key that followed ^a
    Binding(u8),
}

/// Splits keyboard input into bytes for the console and the UI's ^a key
/// bindings. A ^a that isn't followed by a key binding is passed on with the
/// next key, and ^a ^a passes on a single ^a.
#[derive(Default)]
struct InputFilter {
    saw_escape: bool,
}

impl InputFilter {
    fn feed(&mut self, data: &[u8]) -> Vec<Input> {
        let mut inputs = Vec::new();
        let mut console = Vec::with_capacity(data.len());
        for &b in data {
            if !self.saw_escape {
                if b == ESCAPE {
                    self.saw_escape = true;
                } else {
                    console.push(b);
                }
                continue;
            }

            self.saw_escape = false;
            if b == ESCAPE {
                console.push(ESCAPE);
            } else if KEY_BINDINGS.contains(&b) {
                if !console.is_empty() {
                    inputs.push(Input::Console(std::mem::take(&mut console)));
                }
                inputs.push(Input::Binding(b));
            } else {
                console.extend([ESCAPE, b]);
            }
        }
        if !console.is_empty() {
            inputs.push(Input::Console(console));
        }
        inputs
    }
}

/// A device console shown in the UI
struct Session {
    device: Device,
    parser: vt100::Parser,
    size_setting: TerminalSizeSetting,
    /// Console output, None once the console has closed it
    output: Option<BoxStream<'static, Bytes>>,
    /// Keyboard input for the console. Unbounded so a console that is slow
    /// to take input doesn't hold up the UI; input is only queued as fast as
    /// the user types or pastes it.
    input_tx: futures::channel::mpsc::UnboundedSender<Bytes>,
    input_filter: InputFilter,
    /// Mode changes, made one after the other in the background
    mode_tx: UnboundedSender<&'static [&'static str]>,
    /// Message shown at the bottom of the console until the next key press
    status: Option<String>,
}

impl Session {
    async fn new(
        device: Device,
        mut console: DeviceConsole,
        size_setting: TerminalSizeSetting,
        scrollback_lines: usize,
        area: Size,
        status_tx: UnboundedSender<String>,
    ) -> anyhow::Result<Self> {
        let output = console.stream_output().await?.boxed();

        let (input_tx, input_rx) = futures::channel::mpsc::unbounded();
        tokio::spawn(async move {
            let _ = console.stream_input(input_rx).await;
        });

        // Change modes in the background, so console output keeps flowing
        // while it happens, but one request at a time so they take effect in
        // the order the keys were pressed. Failures are reported through
        // `status_tx`.
        let (mode_tx, mut mode_rx) = unbounded_channel::<&'static [&'static str]>();
        let mode_device = device.clone();
        tokio::spawn(async move {
            while let Some(modes) = mode_rx.recv().await {
                for mode in modes {
                    if let Err(e) = mode_device.change_mode(*mode).await {
                        let _ = status_tx.send(format!(
                            "Failed to change mode to \"{mode}\": {}",
                            e.message()
                        ));
                        break;
                    }
                }
            }
        });

        let size = size_setting.resolve(area);
        Ok(Self {
            device,
            parser: vt100::Parser::new(size.height, size.width, scrollback_lines),
            size_setting,
            output: Some(output),
            input_tx,
            input_filter: InputFilter::default(),
            mode_tx,
            status: None,
        })
    }

    fn resize(&mut self, area: Size) {
        let size = self.size_setting.resolve(area);
        self.parser.screen_mut().set_size(size.height, size.width);
    }

    /// Wait for console output. Returns None once when the console closes and
    /// never resolves after that.
    async fn next_output(&mut self) -> Option<Bytes> {
        let Some(output) = &mut self.output else {
            return std::future::pending().await;
        };
        let data = output.next().await;
        if data.is_none() {
            self.output = None;
        }
        data
    }

    fn process_output(&mut self, data: &[u8]) {
        self.parser.process(data);
    }

    /// Handle keyboard input. Bytes are passed to the console unchanged,
    /// except for ^a followed by one of the UI's key bindings.
    async fn handle_input(&mut self, data: &[u8]) -> Option<Action> {
        self.status = None;

        for input in self.input_filter.feed(data) {
            match input {
                Input::Console(data) => {
                    if self.input_tx.unbounded_send(data.into()).is_err() {
                        self.status = Some("Console input closed".to_string());
                    }
                }
                Input::Binding(b'q') => return Some(Action::Quit),
                Input::Binding(b's') => return Some(Action::SwitchDevice),
                Input::Binding(b'o') => self.change_mode(&["on"]),
                Input::Binding(b'f') => self.change_mode(&["off"]),
                Input::Binding(b'r') => self.change_mode(&["off", "on"]),
                Input::Binding(b'k') => {
                    let offset = self.parser.screen().scrollback();
                    self.parser.screen_mut().set_scrollback(offset + 1);
                }
                Input::Binding(b'j') => {
                    let offset = self.parser.screen().scrollback();
                    self.parser
                        .screen_mut()
                        .set_scrollback(offset.saturating_sub(1));
                }
                Input::Binding(_) => self.parser.screen_mut().set_scrollback(0),
            }
        }
        None
    }

    fn change_mode(&self, modes: &'static [&'static str]) {
        let _ = self.mode_tx.send(modes);
    }

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let size = self.size_setting.resolve(area.as_size());
        let term_area = Rect::new(
            0,
            0,
            size.width.min(area.width),
            size.height.min(area.height),
        );

        let screen = self.parser.screen();
        frame.render_widget(ui_term::UiTerm::new(screen), term_area);
        if !screen.hide_cursor() && screen.scrollback() == 0 {
            let cursor = screen.cursor_position();
            frame.set_cursor_position((cursor.1 + term_area.x, cursor.0 + term_area.y));
        }

        let status = match (&self.status, &self.output) {
            (Some(status), _) => Some(status.as_str()),
            (None, None) => Some("Console closed"),
            (None, Some(_)) => None,
        };
        if let Some(status) = status {
            let line = Rect::new(
                term_area.x,
                term_area.bottom().saturating_sub(1),
                term_area.width,
                1,
            );
            frame.render_widget(
                Span::styled(
                    format!(" {status} "),
                    Style::reset().bg(Color::LightRed).fg(Color::Black),
                ),
                line,
            );
        }
    }
}

/// Keys the device picker reacts to
enum PickerKey {
    Up,
    Down,
    Enter,
    Back,
}

/// Parse the keys in `data`. Returns the keys and the number of bytes used;
/// the bytes left over are the start of an escape sequence, which may be
/// completed by the next read.
fn picker_keys(data: &[u8]) -> (Vec<PickerKey>, usize) {
    let mut keys = Vec::new();
    let mut used = 0;
    while used < data.len() {
        let (key, len) = match &data[used..] {
            [0x1b, b'[' | b'O', b'A', ..] => (Some(PickerKey::Up), 3),
            [0x1b, b'[' | b'O', b'B', ..] => (Some(PickerKey::Down), 3),
            // Incomplete escape sequence, wait for the rest of it
            [0x1b] | [0x1b, b'[' | b'O'] => break,
            // Some other escape sequence, ignore the rest of the input
            [0x1b, b'[' | b'O', ..] => return (keys, data.len()),
            // Esc on its own; it isn't a key binding as it can't be told
            // apart from the start of a sequence without waiting
            [0x1b, ..] => (None, 1),
            [b'q', ..] => (Some(PickerKey::Back), 1),
            [b'k', ..] => (Some(PickerKey::Up), 1),
            [b'j', ..] => (Some(PickerKey::Down), 1),
            [b'\r' | b'\n', ..] => (Some(PickerKey::Enter), 1),
            _ => (None, 1),
        };
        keys.extend(key);
        used += len;
    }
    (keys, used)
}

/// A picked device whose console isn't available yet
struct Waiting {
    name: String,
    device: Device,
    console: DeviceConsole,
}

/// List of devices to pick one from
struct DevicePicker {
    items: Vec<Item>,
    list_state: ListState,
    error: Option<String>,
    waiting: Option<Waiting>,
    /// Start of an escape sequence split across keyboard reads
    pending: Vec<u8>,
}

enum PickerAction {
    Select(usize),
    Back,
}

impl DevicePicker {
    fn new(items: Vec<Item>, current: Option<u64>) -> Self {
        let selected = current
            .and_then(|id| items.iter().position(|item| item.id == id))
            .unwrap_or(0);
        Self {
            items,
            list_state: ListState::default().with_selected(Some(selected)),
            error: None,
            waiting: None,
            pending: Vec::new(),
        }
    }

    fn handle_input(&mut self, data: &[u8]) -> Option<PickerAction> {
        self.pending.extend_from_slice(data);
        let (keys, used) = picker_keys(&self.pending);
        self.pending.drain(..used);
        for key in keys {
            self.error = None;
            let selected = self.list_state.selected().unwrap_or(0);
            match key {
                PickerKey::Back => return Some(PickerAction::Back),
                _ if self.waiting.is_some() => {}
                PickerKey::Up => self.list_state.select(Some(selected.saturating_sub(1))),
                PickerKey::Down => self
                    .list_state
                    .select(Some((selected + 1).min(self.items.len() - 1))),
                PickerKey::Enter => return Some(PickerAction::Select(selected)),
            }
        }
        None
    }

    /// Render the list; `can_go_back` tells whether q returns to a running
    /// session rather than quitting
    fn render(&mut self, frame: &mut Frame, can_go_back: bool) {
        let title = if can_go_back {
            " Select a device (↑/↓ or j/k to move, Enter to select, q to go back) "
        } else {
            " Select a device (↑/↓ or j/k to move, Enter to select, q to quit) "
        };
        let [list_area, message_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());

        let list = List::new(self.items.iter().map(|item| item.name.as_str()))
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(Style::new().reversed())
            .highlight_symbol("> ");
        frame.render_stateful_widget(list, list_area, &mut self.list_state);

        if let Some(waiting) = &self.waiting {
            frame.render_widget(
                Paragraph::new(format!(
                    "Waiting for the console of {}... (q to cancel)",
                    waiting.name
                )),
                message_area,
            );
        } else if let Some(error) = &self.error {
            frame.render_widget(
                Span::styled(
                    format!(" {error} "),
                    Style::reset().bg(Color::LightRed).fg(Color::Black),
                ),
                message_area,
            );
        }
    }
}

struct App {
    boardswarm: Boardswarm,
    console_args: DeviceConsoleArgs,
    size_setting: TerminalSizeSetting,
    scrollback_lines: usize,
    area: Size,
    /// Errors from sessions' background work, shown in the session
    status_tx: UnboundedSender<String>,
    session: Option<Box<Session>>,
    /// Shown instead of the session while picking a device
    picker: Option<DevicePicker>,
}

impl App {
    async fn handle_input(&mut self, data: &[u8]) -> Option<Action> {
        let Some(picker) = &mut self.picker else {
            let session = self.session.as_mut()?;
            return match session.handle_input(data).await {
                Some(Action::SwitchDevice) => {
                    self.switch_device().await;
                    None
                }
                action => action,
            };
        };

        match picker.handle_input(data)? {
            PickerAction::Select(index) => {
                let item = picker.items[index].clone();
                self.select(item).await;
            }
            PickerAction::Back => {
                if picker.waiting.take().is_none() {
                    self.picker = None;
                    if self.session.is_none() {
                        return Some(Action::Quit);
                    }
                }
            }
        }
        None
    }

    /// Show the device picker over the running session, which keeps running
    /// until another device is picked
    async fn switch_device(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        match self.boardswarm.list(ItemType::Device).await {
            Ok(items) if items.is_empty() => {
                session.status = Some("No devices available on the server".to_string())
            }
            Ok(items) => {
                self.picker = Some(DevicePicker::new(items, Some(session.device.id())));
            }
            Err(e) => session.status = Some(format!("Failed to list devices: {e}")),
        }
    }

    async fn select(&mut self, item: Item) {
        // Picking the device that is already open goes back to it, unless its
        // console has closed, in which case it is opened again
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.device.id() == item.id && session.output.is_some())
        {
            self.picker = None;
            return;
        }

        let found = async {
            let device = DeviceBuilder::from_client(self.boardswarm.clone())
                .by_id(item.id)
                .await?;
            let console = self.console_args.find(&device)?;
            anyhow::Ok((device, console))
        }
        .await;

        match found {
            Ok((device, console)) if console.available() => self.start(device, console).await,
            Ok((device, console)) if self.console_args.wait => {
                if let Some(picker) = &mut self.picker {
                    picker.waiting = Some(Waiting {
                        name: item.name,
                        device,
                        console,
                    });
                }
            }
            Ok(_) => self.show_error(format!("Console of {} not available", item.name)),
            Err(e) => self.show_error(format!("{e:#}")),
        }
    }

    /// Open a session on the console, replacing the running one if any, and
    /// leave the device picker
    async fn start(&mut self, device: Device, console: DeviceConsole) {
        match Session::new(
            device,
            console,
            self.size_setting.clone(),
            self.scrollback_lines,
            self.area,
            self.status_tx.clone(),
        )
        .await
        {
            Ok(session) => {
                self.session = Some(Box::new(session));
                self.picker = None;
            }
            Err(e) => self.show_error(format!("{e:#}")),
        }
    }

    async fn console_available(&mut self) {
        if let Some(waiting) = self.picker.as_mut().and_then(|p| p.waiting.take()) {
            self.start(waiting.device, waiting.console).await;
        }
    }

    fn show_error(&mut self, error: String) {
        if let Some(picker) = &mut self.picker {
            picker.error = Some(error);
        }
    }

    fn render(&mut self, frame: &mut Frame) {
        if let Some(picker) = &mut self.picker {
            picker.render(frame, self.session.is_some());
        } else if let Some(session) = &self.session {
            session.render(frame);
        }
    }
}

async fn session_output(session: &mut Option<Box<Session>>) -> Option<Bytes> {
    match session {
        Some(session) => session.next_output().await,
        None => std::future::pending().await,
    }
}

async fn console_available(picker: &Option<DevicePicker>) {
    match picker.as_ref().and_then(|p| p.waiting.as_ref()) {
        Some(waiting) => waiting.console.wait_available().await,
        None => std::future::pending().await,
    }
}

fn terminal_area(tui: &DefaultTerminal) -> Size {
    tui.size().unwrap_or(DEFAULT_SIZE)
}

/// Run the UI on the given device and console, or let the user pick a device
/// first if none is given
pub async fn run_ui(
    mut boardswarm: Boardswarm,
    target: Option<(Device, DeviceConsole)>,
    console_args: DeviceConsoleArgs,
    terminal_size_setting: TerminalSizeSetting,
    scrollback_lines: usize,
) -> anyhow::Result<()> {
    let picker = if target.is_none() {
        let items = boardswarm.list(ItemType::Device).await?;
        if items.is_empty() {
            anyhow::bail!("No devices available on the server");
        }
        Some(DevicePicker::new(items, None))
    } else {
        None
    };

    let (status_tx, status_rx) = unbounded_channel();
    let mut tui = ratatui::init();
    let mut app = App {
        boardswarm,
        console_args,
        size_setting: terminal_size_setting,
        scrollback_lines,
        area: terminal_area(&tui),
        status_tx,
        session: None,
        picker,
    };
    let result = run(&mut tui, &mut app, target, status_rx).await;
    ratatui::restore();
    result
}

async fn run(
    tui: &mut DefaultTerminal,
    app: &mut App,
    target: Option<(Device, DeviceConsole)>,
    mut status_rx: UnboundedReceiver<String>,
) -> anyhow::Result<()> {
    let mut input = ReaderStream::new(tokio::io::stdin());
    let mut resized = signal(SignalKind::window_change())?;

    if let Some((device, console)) = target {
        let session = Session::new(
            device,
            console,
            app.size_setting.clone(),
            app.scrollback_lines,
            app.area,
            app.status_tx.clone(),
        )
        .await?;
        app.session = Some(Box::new(session));
    }

    loop {
        app.area = terminal_area(tui);
        if let Some(session) = &mut app.session {
            session.resize(app.area);
        }
        tui.draw(|f| app.render(f))?;

        tokio::select! {
            data = input.next() => {
                let Some(data) = data.transpose()? else {
                    break;
                };
                if let Some(Action::Quit) = app.handle_input(&data).await {
                    break;
                }
            }
            data = session_output(&mut app.session) => {
                if let (Some(data), Some(session)) = (data, &mut app.session) {
                    session.process_output(&data);
                }
            }
            _ = console_available(&app.picker) => app.console_available().await,
            Some(status) = status_rx.recv() => {
                if let Some(session) = &mut app.session {
                    session.status = Some(status);
                }
            }
            _ = resized.recv() => {}
        }
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn input_filter() {
        use Input::*;

        let mut filter = InputFilter::default();
        assert_eq!(filter.feed(b"ls\r"), vec![Console(b"ls\r".to_vec())]);

        // Escape sequences and other control characters pass through
        assert_eq!(
            filter.feed(b"\x1b\x1b[A\x1bb\x03\x1c"),
            vec![Console(b"\x1b\x1b[A\x1bb\x03\x1c".to_vec())]
        );

        // Key bindings are split out in order
        assert_eq!(
            filter.feed(b"ab\x01kcd\x01q"),
            vec![
                Console(b"ab".to_vec()),
                Binding(b'k'),
                Console(b"cd".to_vec()),
                Binding(b'q')
            ]
        );

        // ^a and its key can arrive in separate reads
        assert_eq!(filter.feed(b"\x01"), vec![]);
        assert_eq!(filter.feed(b"o"), vec![Binding(b'o')]);

        // ^a without a key binding reaches the console
        assert_eq!(filter.feed(b"\x01"), vec![]);
        assert_eq!(filter.feed(b"e"), vec![Console(b"\x01e".to_vec())]);
        assert_eq!(filter.feed(b"\x01\x01q"), vec![Console(b"\x01q".to_vec())]);
    }

    #[test]
    fn picker_keys() {
        use PickerKey::*;

        let keys = |data: &[u8]| -> Vec<&'static str> {
            super::picker_keys(data)
                .0
                .into_iter()
                .map(|key| match key {
                    Up => "up",
                    Down => "down",
                    Enter => "enter",
                    Back => "back",
                })
                .collect()
        };

        assert_eq!(
            keys(b"\x1b[B\x1bOBj\x1b[Ak"),
            ["down", "down", "down", "up", "up"]
        );
        assert_eq!(keys(b"\r"), ["enter"]);
        assert_eq!(keys(b"q"), ["back"]);
        assert_eq!(keys(b"j\x1b[5~j"), ["down"]);
        // Esc followed by another key is ignored
        assert_eq!(keys(b"\x1bj\x1b\x1b[A"), ["down", "up"]);

        // An escape sequence can be split across reads
        assert_eq!(super::picker_keys(b"j\x1b").1, 1);
        assert_eq!(super::picker_keys(b"j\x1b[").1, 1);
        let mut picker = DevicePicker::new(
            (0..3)
                .map(|id| Item {
                    id,
                    name: id.to_string(),
                    instance: None,
                })
                .collect(),
            None,
        );
        for data in [&b"\x1b"[..], b"[", b"B", b"\x1b", b"[B"] {
            assert!(picker.handle_input(data).is_none());
        }
        assert_eq!(picker.list_state.selected(), Some(2));
        assert_eq!(keys(b"x"), Vec::<&str>::new());
    }

    #[test]
    fn terminal_size_setting() {
        // Nominal

        // auto string
        let size = TerminalSizeSetting::from_str("auto");
        assert_eq!(size, Ok(TerminalSizeSetting::Auto));

        // Fixed string
        let size = TerminalSizeSetting::from_str("166x58");
        assert_eq!(
            size,
            Ok(TerminalSizeSetting::Fixed(Size {
                width: 166,
                height: 58
            }))
        );

        // Errors

        // Invalid string
        let size = TerminalSizeSetting::from_str("random");
        assert_eq!(size, Err(TerminalSizeSettingError::ParseError));

        // Only a width
        let size = TerminalSizeSetting::from_str("80");
        assert_eq!(size, Err(TerminalSizeSettingError::ParseError));

        // No height
        let size = TerminalSizeSetting::from_str("80x");
        assert_eq!(size, Err(TerminalSizeSettingError::ParseError));

        // Invalid width format
        let size = TerminalSizeSetting::from_str("80xA");
        assert_eq!(size, Err(TerminalSizeSettingError::ParseError));

        // Invalid height format
        let size = TerminalSizeSetting::from_str("Ax24");
        assert_eq!(size, Err(TerminalSizeSettingError::ParseError));

        // Null width value
        let size = TerminalSizeSetting::from_str("0x24");
        assert_eq!(size, Err(TerminalSizeSettingError::InvalidSizeError));

        // Null height value
        let size = TerminalSizeSetting::from_str("80x0");
        assert_eq!(size, Err(TerminalSizeSettingError::InvalidSizeError));
    }
}
