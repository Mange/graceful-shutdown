use anstyle::{AnsiColor, Color, Style};

pub const ERROR: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Red)));
pub const WARNING: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)));

pub const PROCESS_NAME: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)));
pub const COMMANDLINE: Style = Style::new().dimmed();
