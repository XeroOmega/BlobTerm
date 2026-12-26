//! BlobTerm v2 – phase 1 spike: a libcosmic window with the blob look.

use cosmic::app::Settings;
use cosmic::iced::{Border, Color, Length, Size};
use cosmic::prelude::*;
use cosmic::{Core, executor, iced, widget};

const APP_ID: &str = "io.github.xeroomega.BlobTerm";

/// Blob accents (user-configurable later); the window itself follows the COSMIC theme.
#[derive(Clone, Copy)]
struct Accents {
    you: Color,
    ai: Color,
    output: Color,
}

impl Default for Accents {
    fn default() -> Self {
        Self {
            you: Color::from_rgb8(0xf5, 0xa5, 0x24),
            ai: Color::from_rgb8(0xa7, 0x8b, 0xfa),
            output: Color::from_rgb8(0x67, 0xe8, 0xf9),
        }
    }
}

#[derive(Clone, Debug)]
enum Message {
    Input(String),
    Submit,
    Mode(usize),
}

struct App {
    core: Core,
    accents: Accents,
    input: String,
    mode: usize,
    blobs: Vec<(Kind, String, String)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    You,
    Ai,
    Output,
}

impl cosmic::Application for App {
    type Executor = executor::Default;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: ()) -> (Self, cosmic::app::Task<Message>) {
        let blobs = vec![
            (Kind::You, "👤 YOU".into(), "echo hello-from-you; false".into()),
            (Kind::Output, "◆ OUTPUT  ✗ 1".into(), "hello-from-you".into()),
            (Kind::Ai, "🤖 build · gpt-oss-20b".into(), "ls -la; python3 -c 'print(6*7)'".into()),
            (Kind::Output, "◆ OUTPUT  ✓ 0".into(), "total 0\ndrwxrwxr-x 2 you you 40 .\n42".into()),
        ];
        let mut app = App { core, accents: Accents::default(), input: String::new(), mode: 0, blobs };
        let title = match app.core.main_window_id() {
            Some(id) => app.set_window_title("BlobTerm".into(), id),
            None => cosmic::app::Task::none(),
        };
        (app, title)
    }

    fn header_start(&self) -> Vec<Element<'_, Message>> {
        let you = if self.mode == 0 { widget::button::suggested("👤 You") } else { widget::button::standard("👤 You") };
        let ai = if self.mode == 1 { widget::button::suggested("🤖 build · gpt-oss-20b") } else { widget::button::standard("🤖 build · gpt-oss-20b") };
        vec![you.on_press(Message::Mode(0)).into(), ai.on_press(Message::Mode(1)).into()]
    }

    fn update(&mut self, message: Message) -> cosmic::app::Task<Message> {
        match message {
            Message::Input(v) => self.input = v,
            Message::Submit => {
                if !self.input.trim().is_empty() {
                    let cmd = std::mem::take(&mut self.input);
                    self.blobs.push((Kind::You, "👤 YOU".into(), cmd));
                }
            }
            Message::Mode(m) => self.mode = m,
        }
        cosmic::app::Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        let mut feed = widget::column::with_capacity(self.blobs.len()).spacing(spacing.space_xs);
        for (kind, title, body) in &self.blobs {
            let accent = match kind {
                Kind::You => self.accents.you,
                Kind::Ai => self.accents.ai,
                Kind::Output => self.accents.output,
            };
            let card = widget::column::with_capacity(2)
                .spacing(spacing.space_xxs)
                .push(widget::text::heading(title.clone()).class(cosmic::theme::Text::Color(accent)))
                .push(widget::text::monotext(body.clone()));
            let accent_c = accent;
            feed = feed.push(
                widget::container(card)
                    .padding(spacing.space_s)
                    .width(Length::Fill)
                    .class(cosmic::theme::Container::custom(move |theme| {
                        let bg = theme.cosmic().primary_component_color();
                        iced::widget::container::Style {
                            background: Some(iced::Background::Color(Color { a: 1.0, ..bg.into() })),
                            border: Border { color: accent_c, width: 2.0, radius: 10.0.into() },
                            ..Default::default()
                        }
                    })),
            );
        }
        let input = widget::row::with_capacity(2)
            .spacing(spacing.space_xs)
            .push(
                widget::text_input::text_input("Enter a command or paste an AI blob…", &self.input)
                    .on_input(Message::Input)
                    .on_submit(|_| Message::Submit)
                    .width(Length::Fill),
            )
            .push(widget::button::suggested("▶ Run").on_press(Message::Submit));
        widget::column::with_capacity(2)
            .padding(spacing.space_s)
            .spacing(spacing.space_s)
            .push(widget::scrollable(feed).height(Length::Fill))
            .push(input)
            .into()
    }
}

fn main() -> cosmic::iced::Result {
    let settings = Settings::default().size(Size::new(1000.0, 720.0));
    cosmic::app::run::<App>(settings, ())
}
