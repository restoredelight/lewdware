//! The Metadata view: the pack's icon (`super::icon`), title, creator, name, description and
//! version. Ported from
//! `pack-editor/src/lib/Options.svelte`.
//!
//! The name is the pack's identity (`design/identity.md`): what players' settings and saved
//! progress follow. It's set at the first save, checked as it's typed, and when the title or
//! creator has moved on from it, the view offers to update it. Never automatically.
//!
//! Each field commits on Enter or when it loses focus (the description, being multi-line, only
//! on losing focus); Escape puts back what's stored. A field the author isn't in follows the
//! pack, so undo and redo show up in it.

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::SharedString;
use gpui_kit::{div, px, Context, Entity, Focusable, Subscription, Window};
use pack_editor_core::changes::Scope;
use pack_editor_core::pack::ops::lifecycle::{suggested_name, validate_pack_name, MetadataField};
use shared::pack::Metadata;
use shared::slug::Slug;

use crate::editor::{CommitPending, Editor, EditorEvent};
use crate::theme::{self, c};
use crate::ui::{self, Button, Size, Variant};

const NAME_WARNING: &str =
    "Players' settings and saved progress follow this name. Changing it starts them fresh.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Title,
    Creator,
    Name,
    Version,
}

const LINES: [Field; 4] = [Field::Title, Field::Creator, Field::Name, Field::Version];

impl Field {
    fn stored(self, metadata: &Metadata) -> String {
        match self {
            Field::Title => metadata.title.clone(),
            Field::Creator => metadata.creator.clone().unwrap_or_default(),
            Field::Name => metadata
                .name
                .as_ref()
                .map(Slug::to_string)
                .unwrap_or_default(),
            Field::Version => metadata.version.clone().unwrap_or_default(),
        }
    }

    fn edit(self, text: String) -> MetadataField {
        match self {
            Field::Title => MetadataField::Title(text),
            Field::Creator => MetadataField::Creator(Some(text)),
            Field::Name => MetadataField::Name(text),
            Field::Version => MetadataField::Version(Some(text)),
        }
    }

    /// A field that can't be cleared: a blank commit puts the stored value back.
    fn required(self) -> bool {
        matches!(self, Field::Title | Field::Name)
    }
}

pub struct MetadataView {
    editor: Entity<Editor>,
    icon: Entity<super::icon::IconView>,
    title: Entity<InputState>,
    creator: Entity<InputState>,
    name: Entity<InputState>,
    /// Why what's typed in the name field can't be a name, checked as it's typed.
    name_error: Option<SharedString>,
    version: Entity<InputState>,
    description: Entity<TextareaState>,
    /// Fields typed in since they were last committed (`None` is the description).
    edited: Vec<Option<Field>>,
    _subscriptions: Vec<Subscription>,
}

impl MetadataView {
    pub fn new(editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let metadata = editor.read(cx).session().metadata();
        let mut subscriptions = Vec::new();

        let mut line = |field: Field, placeholder: &'static str, cx: &mut Context<Self>| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(field.stored(&metadata))
            });
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } | InputEvent::Blur => {
                        this.edited.retain(|edited| *edited != Some(field));
                        let text = input.read(cx).value().to_string();
                        this.commit_line(field, text, input, window, cx);
                    }
                    InputEvent::Change => {
                        if !this.edited.contains(&Some(field)) {
                            this.edited.push(Some(field));
                        }
                        if field == Field::Name {
                            this.check_name(cx);
                        }
                        this.commit_unfocused(window, cx);
                    }
                    _ => this.commit_unfocused(window, cx),
                },
            ));
            input
        };
        let title = line(Field::Title, "Pack title", cx);
        let creator = line(Field::Creator, "Creator name", cx);
        let name = line(Field::Name, "Set when the pack is first saved", cx);
        let version = line(Field::Version, "e.g. 1.0.0", cx);

        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(4, 12)
                .placeholder("Optional description")
                .default_value(metadata.description.clone().unwrap_or_default())
        });
        // Blur isn't reliably reported (the multi-line state never reports it, and the headless
        // check sees none from single-line fields either), so each field also notes that it's
        // been edited, and is committed once it no longer has focus: checked on render and on
        // the other fields' events.
        subscriptions.push(cx.subscribe_in(
            &description,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) && !this.edited.contains(&None) {
                    this.edited.push(None);
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &editor,
            window,
            |this, _, _: &CommitPending, window, cx| this.commit_edited(window, cx),
        ));
        subscriptions.push(cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &EditorEvent, window, cx| match event {
                EditorEvent::Changed(changes) => {
                    if changes.scopes.contains(Scope::Metadata) {
                        this.follow_pack(window, cx);
                    }
                }
            },
        ));

        for input in [&title, &creator, &name, &version] {
            subscriptions.extend(ui::track_focus_of(input, window, cx));
        }
        subscriptions.extend(ui::track_focus_of(&description, window, cx));
        let icon = cx.new(|cx| super::icon::IconView::new(editor.clone(), window, cx));
        Self {
            editor,
            icon,
            title,
            creator,
            name,
            name_error: None,
            version,
            description,
            edited: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    fn commit_line(
        &mut self,
        field: Field,
        text: String,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stored = field.stored(&self.editor.read(cx).session().metadata());
        // A blank title or name isn't allowed, and a name that isn't one has already said why as
        // it was typed: put the stored one back rather than complain again.
        let refused = (field.required() && text.trim().is_empty())
            || (field == Field::Name && validate_pack_name(text.trim()).is_err());
        if !refused && text.trim() != stored {
            let applied = self.editor.update(cx, |editor, cx| {
                editor.apply(cx, |session| session.set_metadata(field.edit(text.clone())))
            });
            if field == Field::Creator && applied == Some(true) {
                remember_author(text);
            }
        }
        if field == Field::Name {
            self.name_error = None;
        }
        // Show what was stored (trimmed, or unchanged after a refusal).
        let shown = field.stored(&self.editor.read(cx).session().metadata());
        if input.read(cx).value().as_ref() != shown {
            input.update(cx, |input, cx| input.set_value(shown, window, cx));
        }
    }

    fn commit_description(
        &mut self,
        text: String,
        input: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stored = self.editor.read(cx).session().metadata().description;
        if text.trim() != stored.as_deref().unwrap_or_default() {
            self.editor.update(cx, |editor, cx| {
                editor.apply(cx, |session| {
                    session.set_metadata(MetadataField::Description(Some(text)))
                });
            });
        }
        let shown = self
            .editor
            .read(cx)
            .session()
            .metadata()
            .description
            .unwrap_or_default();
        if input.read(cx).value().as_ref() != shown {
            input.update(cx, |input, cx| input.set_value(shown, window, cx));
        }
    }

    /// Commits each edited field that no longer has focus.
    fn commit_unfocused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_pending(false, window, cx);
    }

    /// Commits every edited field, focused or not ([`CommitPending`]).
    fn commit_edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_pending(true, window, cx);
    }

    fn commit_pending(&mut self, even_focused: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.edited);
        for field in pending {
            let focused = match field {
                Some(field) => self.input(field).focus_handle(cx).is_focused(window),
                None => self.description.focus_handle(cx).is_focused(window),
            };
            if focused && !even_focused {
                self.edited.push(field);
                continue;
            }
            match field {
                Some(field) => {
                    let input = self.input(field).clone();
                    let text = input.read(cx).value().to_string();
                    self.commit_line(field, text, &input, window, cx);
                }
                None => {
                    let input = self.description.clone();
                    let text = input.read(cx).value().to_string();
                    self.commit_description(text, &input, window, cx);
                }
            }
        }
    }

    /// Puts back the stored value of the field being edited (Escape).
    fn revert(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        self.edited.retain(|edited| *edited != Some(field));
        let stored = field.stored(&self.editor.read(cx).session().metadata());
        let input = self.input(field).clone();
        input.update(cx, |input, cx| input.set_value(stored, window, cx));
        crate::app::leave_field(window, cx);
    }

    fn input(&self, field: Field) -> &Entity<InputState> {
        match field {
            Field::Title => &self.title,
            Field::Creator => &self.creator,
            Field::Name => &self.name,
            Field::Version => &self.version,
        }
    }

    /// Checks what's in the name field, for the error under it.
    fn check_name(&mut self, cx: &mut Context<Self>) {
        let text = self.name.read(cx).value().to_string();
        let stored = Field::Name.stored(&self.editor.read(cx).session().metadata());
        self.name_error = match text.trim() {
            // Blank goes back to what's stored on commit; nothing to say yet.
            "" => None,
            text if text == stored => None,
            text => validate_pack_name(text)
                .err()
                .map(|error| error.to_string().into()),
        };
        cx.notify();
    }

    /// Sets the name to `name`: the "Update name" button.
    fn update_name(&mut self, name: Slug, window: &mut Window, cx: &mut Context<Self>) {
        self.edited.retain(|edited| *edited != Some(Field::Name));
        self.name_error = None;
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| {
                session.set_metadata(MetadataField::Name(name.to_string()))
            });
        });
        let shown = Field::Name.stored(&self.editor.read(cx).session().metadata());
        self.name
            .update(cx, |input, cx| input.set_value(shown, window, cx));
    }

    /// The name field, with what the name is for under it, any error in what's typed, and the
    /// offer to update it when the title or creator has moved on.
    fn name_field(&self, window: &Window, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let metadata = self.editor.read(cx).session().metadata();
        let suggestion = suggested_name(&metadata);
        let view = cx.entity();
        div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(self.line_field(Field::Name, "Name", window, cx))
            .child(ui::hint(NAME_WARNING))
            .when_some(self.name_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(theme::DANGER))
                        .child(error),
                )
            })
            .when_some(suggestion, |this, name| {
                let label = format!("Update name to {name}");
                this.child(
                    div().flex().child(
                        Button::new("update-pack-name", label)
                            .variant(Variant::Secondary)
                            .size(Size::Compact)
                            .on_click(move |_, window, cx| {
                                let name = name.clone();
                                view.update(cx, |this, cx| this.update_name(name, window, cx));
                            }),
                    ),
                )
            })
            .into_any_element()
    }

    /// Brings the fields the author isn't in up to date with the pack (undo, redo, another view).
    fn follow_pack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let metadata = self.editor.read(cx).session().metadata();
        for field in LINES {
            let input = self.input(field).clone();
            let stored = field.stored(&metadata);
            if !input.focus_handle(cx).is_focused(window)
                && input.read(cx).value().as_ref() != stored
            {
                input.update(cx, |input, cx| input.set_value(stored, window, cx));
            }
        }
        let stored = metadata.description.unwrap_or_default();
        if !self.description.focus_handle(cx).is_focused(window)
            && self.description.read(cx).value().as_ref() != stored
        {
            self.description
                .update(cx, |input, cx| input.set_value(stored, window, cx));
        }
        cx.notify();
    }

    fn line_field(
        &self,
        field: Field,
        label: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let view = cx.entity();
        let focused = self.input(field).focus_handle(cx).is_focused(window);
        div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(field_label(label))
            .child(
                // No padding of its own: the input brings it.
                div()
                    .h(theme::CONTROL_NORMAL)
                    .flex()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(c(if focused { theme::FOCUS } else { theme::BORDER }))
                    .bg(c(theme::SURFACE))
                    .when(!focused, |this| {
                        this.hover(|style| style.border_color(c(theme::BORDER_STRONG)))
                    })
                    .on_key_down(move |event, window, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            view.update(cx, |this, cx| this.revert(field, window, cx));
                        }
                    })
                    .child(
                        Input::new(self.input(field))
                            .appearance(false)
                            .text_size(px(13.))
                            .flex_1(),
                    ),
            )
            .into_any_element()
    }
}

/// Remembers `author` as the default for the next pack or mode (`default_author`), off the UI
/// thread. It's only a default, so a failure is logged and nothing more.
fn remember_author(author: String) {
    std::thread::spawn(move || {
        if let Err(error) = shared::user_config::set_default_author(&author) {
            tracing::warn!("couldn't remember the pack's creator for next time: {error:#}");
        }
    });
}

fn field_label(text: &'static str) -> gpui_kit::Div {
    div()
        .text_size(px(12.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(c(theme::TEXT))
        .child(text)
}

impl Render for MetadataView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.commit_unfocused(window, cx);
        let description_focused = self.description.focus_handle(cx).is_focused(window);
        let fields = div()
            .max_w(px(512.))
            .flex()
            .flex_col()
            .gap_3()
            .child(self.icon.clone())
            .child(self.line_field(Field::Title, "Title", window, cx))
            .child(self.line_field(Field::Creator, "Creator", window, cx))
            .child(self.name_field(window, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(field_label("Description"))
                    .child(
                        // The textarea brings its own padding.
                        div()
                            .rounded(theme::RADIUS_SM)
                            .border_1()
                            .border_color(c(if description_focused {
                                theme::FOCUS
                            } else {
                                theme::BORDER
                            }))
                            .bg(c(theme::SURFACE))
                            .when(!description_focused, |this| {
                                this.hover(|style| style.border_color(c(theme::BORDER_STRONG)))
                            })
                            .child(
                                Textarea::new(&self.description)
                                    .appearance(false)
                                    .text_size(px(13.)),
                            ),
                    ),
            )
            .child(self.line_field(Field::Version, "Version", window, cx));
        ui::page_body("metadata-page", [fields.into_any_element()])
    }
}
