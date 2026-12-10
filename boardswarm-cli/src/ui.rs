use std::{num::ParseIntError, str::FromStr};

use boardswarm_client::device::{Device, DeviceConsole};
use bytes::Bytes;
use futures::{SinkExt, StreamExt, stream::BoxStream};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Rect, Size},
    style::{Color, Style},
    text::Span,
};
use thiserror::Error;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc::{UnboundedSender, unbounded_channel},
};
use tokio_util::io::ReaderStream;

use crate::ui_term;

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
}

/// Keys that act on the UI when they follow ^a
const KEY_BINDINGS: &[u8] = b"qofrkj0\r\n";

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
    input_tx: futures::channel::mpsc::Sender<Bytes>,
    input_filter: InputFilter,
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
    ) -> anyhow::Result<Self> {
        let output = console.stream_output().await?.boxed();

        let (input_tx, input_rx) = futures::channel::mpsc::channel(16);
        tokio::spawn(async move {
            let _ = console.stream_input(input_rx).await;
        });

        let size = size_setting.resolve(area);
        Ok(Self {
            device,
            parser: vt100::Parser::new(size.height, size.width, scrollback_lines),
            size_setting,
            output: Some(output),
            input_tx,
            input_filter: InputFilter::default(),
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
    async fn handle_input(
        &mut self,
        data: &[u8],
        status_tx: &UnboundedSender<String>,
    ) -> Option<Action> {
        self.status = None;

        for input in self.input_filter.feed(data) {
            match input {
                Input::Console(data) => {
                    if self.input_tx.send(data.into()).await.is_err() {
                        self.status = Some("Console input closed".to_string());
                    }
                }
                Input::Binding(b'q') => return Some(Action::Quit),
                Input::Binding(b'o') => self.change_mode(&["on"], status_tx),
                Input::Binding(b'f') => self.change_mode(&["off"], status_tx),
                Input::Binding(b'r') => self.change_mode(&["off", "on"], status_tx),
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

    /// Change the device mode in the background, so console output keeps
    /// flowing while it happens. Failures are reported through `status_tx`.
    fn change_mode(&self, modes: &'static [&'static str], status_tx: &UnboundedSender<String>) {
        let device = self.device.clone();
        let status_tx = status_tx.clone();
        tokio::spawn(async move {
            for mode in modes {
                if let Err(e) = device.change_mode(*mode).await {
                    let _ = status_tx.send(format!(
                        "Failed to change mode to \"{mode}\": {}",
                        e.message()
                    ));
                    break;
                }
            }
        });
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

fn terminal_area(tui: &DefaultTerminal) -> Size {
    tui.size().unwrap_or(DEFAULT_SIZE)
}

pub async fn run_ui(
    device: Device,
    console: DeviceConsole,
    terminal_size_setting: TerminalSizeSetting,
    scrollback_lines: usize,
) -> anyhow::Result<()> {
    let mut tui = ratatui::init();
    let result = run(
        &mut tui,
        device,
        console,
        terminal_size_setting,
        scrollback_lines,
    )
    .await;
    ratatui::restore();
    result
}

async fn run(
    tui: &mut DefaultTerminal,
    device: Device,
    console: DeviceConsole,
    terminal_size_setting: TerminalSizeSetting,
    scrollback_lines: usize,
) -> anyhow::Result<()> {
    let mut input = ReaderStream::new(tokio::io::stdin());
    let mut resized = signal(SignalKind::window_change())?;
    let (status_tx, mut status_rx) = unbounded_channel();

    let mut session = Session::new(
        device,
        console,
        terminal_size_setting,
        scrollback_lines,
        terminal_area(tui),
    )
    .await?;

    loop {
        session.resize(terminal_area(tui));
        tui.draw(|f| session.render(f))?;

        tokio::select! {
            data = input.next() => {
                let Some(data) = data.transpose()? else {
                    break;
                };
                if let Some(Action::Quit) = session.handle_input(&data, &status_tx).await {
                    break;
                }
            }
            data = session.next_output() => {
                if let Some(data) = data {
                    session.process_output(&data);
                }
            }
            Some(status) = status_rx.recv() => session.status = Some(status),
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
