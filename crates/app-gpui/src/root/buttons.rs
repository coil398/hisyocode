use super::*;

pub(super) fn toolbar_button_tooltip<'a>(label: &str, tooltip: &'a str) -> Option<&'a str> {
    (!tooltip.is_empty() && tooltip != label).then_some(tooltip)
}

pub(crate) fn toolbar_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    tooltip: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    toolbar_button_shell(id, label, tooltip, theme).child(toolbar_button_label(label.to_owned()))
}

fn toolbar_button_label(label: impl Into<SharedString>) -> gpui::Div {
    // GPUI replaces the shell's text refinement when the hover color applies.
    crate::theme::single_line(label).text_size(crate::theme::TEXT_XS)
}

fn toolbar_button_shell(
    id: impl Into<gpui::ElementId>,
    label: &str,
    tooltip: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::button_shell(id, crate::ui::ButtonVariant::Ghost, false, true, theme)
        .when_some(toolbar_button_tooltip(label, tooltip), |button, tip| {
            button.tooltip(crate::theme::tooltip(tip.to_owned()))
        })
        .flex_shrink_0().min_w(crate::theme::CONTROL_SM_H).h(crate::theme::CONTROL_SM_H).px_2()
}

pub(crate) fn command_button(
    cx: &mut Context<RootView>, command: &'static str, label: &str, theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    command_button_with_tooltip(cx, command, label, label, theme)
}

pub(super) fn command_button_with_tooltip(
    cx: &mut Context<RootView>, command: &'static str, label: &str, tooltip: &str, theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::compact_button(command, label.to_owned(), crate::ui::ButtonVariant::Secondary, false, true, theme)
        .when_some(toolbar_button_tooltip(label, tooltip), |button, tip| {
            button.tooltip(crate::theme::tooltip(tip.to_owned()))
        })
        .flex_shrink_0()
        .text_color(rgb(theme.fg[1]))
        .debug_selector(move || command.to_owned())
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.activate_from_button(command, window, cx);
        }))
}

impl RootView {
    pub(crate) fn activate_from_button(
        &mut self,
        command: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.last_error = self.activate_command(command).err();
        if self.settings.open && !self.palette.open {
            self.refresh_frame(cx);
        }
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }
}

pub(super) fn dispatch_icon_button(
    cx: &mut Context<RootView>,
    id: &'static str,
    glyph: Icon,
    tooltip: &'static str,
    command: &'static str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    crate::ui::command_icon_button(id, glyph, tooltip, command, ButtonVariant::Ghost, false, true, theme)
        .debug_selector(|| id.into())
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            let _ = root.dispatch(command);
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }))
}

pub(super) fn disclosure_icon(open: bool, theme: Theme) -> impl IntoElement {
    crate::ui::animated_disclosure_icon(open, crate::theme::SP_3, theme.fg[1])
}

pub(super) fn progress_count(id: &'static str, glyph: Icon, count: usize, label: &str, theme: Theme) -> impl IntoElement {
    div().id(id).debug_selector(|| id.into()).flex().items_center().gap_1().flex_shrink_0()
        .px_1p5().py_0p5().rounded(crate::theme::R_SM).bg(rgb(theme.bg[2]))
        .tooltip(crate::theme::tooltip(format!("{label} {count} 件")))
        .child(icon(glyph, px(12.), theme.fg[1]))
        .child(count.to_string())
}

pub(super) fn split_button_shortcut(label: &str) -> (&str, Option<&str>) {
    if let Some((text, key)) = label.split_once("  ") {
        (text, Some(key))
    } else if let Some(index) = label.find(" Ctrl+").or_else(|| label.find(" ⌘")) {
        (&label[..index], Some(&label[index + 1..]))
    } else {
        (label, None)
    }
}

pub(super) fn button(
    cx: &mut Context<RootView>,
    id: &'static str,
    label: &str,
    fill: u32,
    text: u32,
    command: &'static str,
) -> impl IntoElement {
    approval_action_button(cx, id, label, fill, text, command, None)
}
