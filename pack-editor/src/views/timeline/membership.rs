//! "Appears in": which timeline stages one file is in, and putting it in or taking it out of each.
//! One checkbox row per stage; a row whose answer is the author's rather than the tags' says "by
//! hand" and offers to hand it back to them. Nothing here touches tags, so nothing needs a
//! confirmation. Meant for the library's inspector:
//!
//! ```ignore
//! let membership = views::timeline::stage_membership(editor.clone(), file_id, cx);
//! // in render: .child(membership.clone())
//! // when the selection changes: membership.update(cx, |m, cx| m.set_media(new_id, cx));
//! ```
//!
//! It renders nothing when the pack has no stages. It redraws itself on timeline, tag and media
//! changes, so the owner only has to keep it pointed at the right file.

use gpui_kit::prelude::*;
use gpui_kit::{div, px, App, Context, Entity, SharedString, Subscription, Window};
use pack_editor_core::changes::Scope;
use shared::behaviour::editor as queries;

use crate::editor::{Editor, EditorEvent};
use crate::theme::{self, c};
use crate::ui::{self, KeyboardFocus as _};

/// A stage membership strip for `media`. See the module docs for mounting it.
pub fn stage_membership(
    editor: Entity<Editor>,
    media: u64,
    cx: &mut App,
) -> Entity<StageMembership> {
    cx.new(|cx| StageMembership::new(editor, media, cx))
}

pub struct StageMembership {
    editor: Entity<Editor>,
    media: u64,
    label: SharedString,
    _changes: Subscription,
}

impl StageMembership {
    fn new(editor: Entity<Editor>, media: u64, cx: &mut Context<Self>) -> Self {
        let _changes = cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| match event {
            EditorEvent::Changed(changes) => {
                if changes
                    .scopes
                    .intersects(Scope::Timeline | Scope::Tags | Scope::Media)
                {
                    cx.notify();
                }
            }
        });
        Self {
            editor,
            media,
            label: "Appears in".into(),
            _changes,
        }
    }

    /// Points the strip at another file.
    pub fn set_media(&mut self, media: u64, cx: &mut Context<Self>) {
        if self.media != media {
            self.media = media;
            cx.notify();
        }
    }

    fn change(&mut self, stage: String, member: bool, cx: &mut Context<Self>) {
        let media = self.media;
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| {
                session.set_stage_membership(&[media], &stage, member)
            })
        });
        cx.notify();
    }

    fn reset(&mut self, stage: String, cx: &mut Context<Self>) {
        let media = self.media;
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| {
                session.reset_stage_membership(&[media], &stage)
            })
        });
        cx.notify();
    }
}

impl Render for StageMembership {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self.editor.read(cx).session();
        let rows = session
            .read(|c| queries::stage_membership(c, self.media))
            .unwrap_or_default();
        if rows.is_empty() {
            return div().into_any_element();
        }
        let members = rows.iter().filter(|row| row.member).count();
        let total = rows.len();

        let rows = rows.into_iter().enumerate().map(|(index, row)| {
            let (stage, member) = (row.id, row.member);
            let reset_stage = stage.clone();
            div()
                .id(("membership-stage", index))
                .focus_ring_flat()
                .h(px(28.))
                .px_1()
                .flex()
                .items_center()
                .gap_2()
                .rounded(theme::RADIUS_SM)
                .cursor_pointer()
                .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                .child(ui::checkbox(member))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(c(if member { theme::TEXT } else { theme::MUTED }))
                        .child(row.label),
                )
                .when(row.overridden, |this| {
                    this.child(ui::readout("by hand").flex_none()).child(
                        div()
                            .id(("membership-reset", index))
                            .focus_ring_flat()
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(c(theme::MUTED))
                            .underline()
                            .cursor_pointer()
                            .hover(|style| style.text_color(c(theme::TEXT)))
                            .child("Reset")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.reset(reset_stage.clone(), cx)
                            })),
                    )
                })
                .on_click(
                    cx.listener(move |this, _, _, cx| this.change(stage.clone(), !member, cx)),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap_2()
                    .child(ui::hint(self.label.clone()).text_size(px(11.)))
                    .child(ui::readout(format!("{members} of {total}"))),
            )
            .child(div().flex().flex_col().children(rows))
            .into_any_element()
    }
}
