//! The screens: explore, review, running and done.
//!
//! Each function is a pure reading of [`Ruum`], so what a screen shows is
//! always exactly what the state says — there is no second copy of anything to
//! keep in sync.

use gpui_kit::base::CheckboxState;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, DragMoveEvent,
    ElementId, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Rems, SharedString, Stateful, StatefulInteractiveElement as _, Styled,
    Window, anchored, deferred, div, pattern_slash, px, relative, svg,
};
use gpui_omarchy::{
    ActiveTheme, ButtonVariant, ChoiceItem, IconName, Status, Theme,
    alert_dialog, button, button_group, checkbox, dialog_button,
    dialog_description, dialog_popup, dialog_title, separator, with_tooltip,
};
use ruum_core::classify::Category;
use ruum_core::insights::{Candidate, Finding, STALE_DAYS};
use ruum_core::removal::{Plan, RemovalMode, Target};
use ruum_core::size::{human_bytes, human_count};
use ruum_core::tree::Metric;

use gpui_kit::prelude::FluentBuilder as _;

use crate::palette;
use crate::state::{
    AiSetupChoice, ColorMode, Crumb, HostTabKey, PANEL_REMS, Ruum, Screen,
    UpdateUiState, panel_width,
};
use crate::treemap_view::{self, Mosaic};
use crate::ui::{icon, size, space, text};
use crate::widgets;

/// How many marks the review screen lists. Everything above the cap is still
/// removed; the list only stops being exhaustive, which it says out loud.
const LIST_LIMIT: usize = 1200;

/// The whole window.
pub(crate) fn root(
    app: &mut Ruum,
    window: &mut Window,
    cx: &mut Context<'_, Ruum>,
) -> impl IntoElement {
    if app.volumes_open {
        app.prepare_picker_inputs(window, cx);
    }
    if app.screen == Screen::Explore && (app.find_open || !app.find.is_empty())
    {
        app.prepare_find_input(window, cx);
    } else if app.find.is_empty()
        && let Some(input) = app.find_input.clone()
        && !input.read(cx).value().is_empty()
    {
        input.update(cx, |state, cx| state.set_value("", window, cx));
    }
    if app.screen == Screen::Remote {
        app.ensure_ssh_form_inputs(window, cx);
    }
    if app.screen == Screen::Settings {
        app.ensure_watchdog_inputs(window, cx);
        if app.watchdog_inputs_need_sync {
            app.watchdog_inputs_need_sync = false;
            app.sync_watchdog_inputs_from_config(window, cx);
        }
        if app.webhook_form_needs_sync {
            app.webhook_form_needs_sync = false;
            app.sync_webhook_form_inputs(window, cx);
        }
    }
    if app.cloud_redeem_inputs_need_clear {
        app.cloud_redeem_inputs_need_clear = false;
        app.clear_cloud_redeem_inputs(window, cx);
    }
    if app.screen == Screen::Docker {
        app.ensure_local_docker_initialized();
    }
    if app.remote_docker_modal_open {
        app.ensure_review_docker_initialized();
    }
    app.apply_focus(window, cx);
    let theme = cx.omarchy().clone();
    let body = match app.screen {
        Screen::Explore => explore(app, window, cx).into_any_element(),
        Screen::Docker => {
            crate::rail_pages::docker_page(app, window, cx).into_any_element()
        }
        Screen::Remote => {
            crate::rail_pages::remote_page(app, window, cx).into_any_element()
        }
        Screen::Watchdog => {
            crate::rail_pages::watchdog_page(app, window, cx).into_any_element()
        }
        Screen::Settings => {
            crate::rail_pages::settings_page(app, window, cx).into_any_element()
        }
        Screen::Review => review(app, window, cx).into_any_element(),
        Screen::Running => running(app, cx).into_any_element(),
        Screen::Done => done(app, cx).into_any_element(),
    };

    let content = div()
        .flex()
        .flex_row()
        .size_full()
        .child(crate::rail_pages::icon_rail(app, cx).flex_shrink_0())
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .child(body),
        );

    let mut root = div()
        .id("ruum-root")
        .debug_selector(|| "ruum-root".into())
        .track_focus(&app.focus)
        .key_context("Ruum")
        .on_action(cx.listener(|this, _: &crate::app_menu::Find, window, cx| {
            if this.screen == Screen::Explore
                && !this.volumes_open
                && !this.confirm_open
            {
                this.open_find_input(window, cx);
            }
        }))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenExplore, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Explore, cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenDocker, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Docker, cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenRemote, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Remote, cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenWatchdog, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Watchdog, cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenSettings, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Settings, cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::InstallCliCommand, window, cx| {
                if !this.is_editing(window, cx) {
                    this.navigate_rail(Screen::Settings, cx);
                    this.install_or_update_cli(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::Rescan, window, cx| {
                // Where `r` would: not behind the confirmation, and not under
                // the review list or a removal that is still running, and never
                // while editing an input.
                if !this.is_editing(window, cx) && this.can_start_over() {
                    this.start_scan(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::OpenFolder, window, cx| {
                if !this.is_editing(window, cx) && this.can_start_over() {
                    this.open_folder(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::ShowInFinder, window, cx| {
                if !this.is_editing(window, cx) {
                    this.reveal_target(cx);
                }
            },
        ))
        // Only where the history buttons are: the review screen has none.
        .on_action(cx.listener(
            |this, _: &crate::app_menu::GoBack, window, cx| {
                if !this.is_editing(window, cx) && this.screen == Screen::Explore
                {
                    this.go_back(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |this, _: &crate::app_menu::GoForward, window, cx| {
                if !this.is_editing(window, cx) && this.screen == Screen::Explore
                {
                    this.go_forward(cx);
                }
            },
        ))
        .on_action(cx.listener(
            |_, _: &crate::app_menu::ToggleFullscreen, window, _| {
                window.toggle_fullscreen();
            },
        ))
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape"
                && std::mem::take(&mut this.find_escape_cancelled_composition)
            {
                return;
            }
            if this.is_editing(window, cx) && event.keystroke.key != "escape" {
                if event.keystroke.key == "enter" {
                    cx.stop_propagation();
                }
                return;
            }
            if this.zoom_interface(event, window) {
                cx.notify();
                return;
            }
            this.on_key_down(event, cx);
            this.apply_focus(window, cx);
        }))
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme.background)
        .text_color(theme.foreground)
        .font_family(theme.font)
        .text_size(text::BODY)
        .child(content);
    if let Some(tip) = cursor_tooltip(app, window, cx) {
        root = root.child(tip);
    }
    if app.show_help {
        root = root.child(help_overlay(app, cx));
    }
    if app.volumes_open {
        root = root.child(volume_picker_modal(app, window, cx));
    }
    if app.remote_docker_modal_open && app.screen == Screen::Explore {
        root = root.child(crate::rail_pages::remote_docker_modal(app, cx));
    }
    if app.confirm_open {
        root = root.child(delete_dialog(app, cx));
    }
    if let Some(dialog) = remote_connect_dialog(app, cx) {
        root = root.child(dialog);
    }
    if let Some(dialog) = script_generated_dialog(app, cx) {
        root = root.child(dialog);
    }
    if let Some(banner) = update_banner_overlay(app, cx) {
        root = root.child(banner);
    }
    if app.update_modal_open {
        root = root.child(crate::rail_pages::update_modal(app, cx));
    }
    if let Some(dialog) = ai_setup_choice_dialog(app, cx) {
        root = root.child(dialog);
    }
    if let Some(dialog) = billing_modal_dialog(app, cx) {
        root = root.child(dialog);
    }
    if let Some(toast) = toast_overlay(app, cx) {
        root = root.child(toast);
    }
    crate::window_chrome::wrap_window_chrome(
        app.window_title().to_owned(),
        root,
        |window, _| window.remove_window(),
    )
}

/// Put a dialog's popup in the middle of the window, and close it when a
/// click lands outside it.
///
/// The base dialog hosts its popup as an ordinary child of a full-window box,
/// so a popup lands in the top-left corner unless something centres it. That
/// something ends up in front of the backdrop, which is what used to receive
/// the click that dismisses a dialog, so the click is taken here instead. The
/// card stops a mouse-down from reaching this wrapper, so a click on the
/// dialog itself stays the dialog's own.
pub(crate) fn centred_popup(
    card: impl IntoElement,
    on_outside: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id("dialog-outside")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        // Any button, as the backdrop took them: a right-click outside closes
        // the dialog too.
        .on_any_mouse_down(move |event, window, cx| {
            cx.stop_propagation();
            on_outside(event, window, cx);
        })
        .child(
            div()
                .id("dialog-card")
                .flex()
                .flex_col()
                .max_w_full()
                .max_h_full()
                .on_any_mouse_down(
                    |_: &MouseDownEvent, _: &mut Window, cx: &mut App| {
                        cx.stop_propagation();
                    },
                )
                .child(card),
        )
}

/// The one question ruum asks: a permanent deletion cannot be undone, so
/// it is an alert dialog that names what goes and what comes back. The trash is
/// reversible and needs no dialog.
fn delete_dialog(app: &Ruum, cx: &mut Context<'_, Ruum>) -> impl IntoElement {
    let locale = app.locale;
    let plan = app.plan();
    let total_count = plan.targets.len();
    let total_bytes = plan.bytes();
    let (native_count, _) = app.native_tool_stats(&plan);
    let is_native_trash_confirm =
        app.removal_mode == RemovalMode::Trash && native_count > 0;
    let title = if is_native_trash_confirm {
        crate::i18n::review::native_confirm_title(native_count, locale)
    } else if let [only] = plan.targets.as_slice()
        && total_count == 1
    {
        crate::i18n::review::delete_title_single(
            &short_name(&only.path),
            locale,
        )
    } else {
        crate::i18n::review::delete_title_many(total_count, locale)
    };
    let body = if is_native_trash_confirm {
        crate::i18n::review::native_confirm_body(
            &human_bytes(total_bytes),
            native_count,
            total_count > native_count,
            locale,
        )
    } else {
        crate::i18n::review::delete_body(&human_bytes(total_bytes), locale)
    };
    let confirm_label = if is_native_trash_confirm {
        crate::i18n::review::native_confirm_action(locale)
    } else {
        crate::i18n::review::delete_confirm(locale)
    };
    let confirm = cx.entity().downgrade();
    let cancel = confirm.clone();
    let actions = div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(space::SM)
        .child(
            dialog_button(
                "delete-cancel",
                crate::i18n::review::cancel(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            })),
        )
        .child(
            dialog_button(
                "delete-confirm",
                confirm_label,
                ButtonVariant::Danger,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.confirm_delete(cx);
                this.apply_focus(window, cx);
            })),
        );
    let popup = dialog_popup(cx)
        .child(dialog_title(title, cx))
        .child(dialog_description(body, cx))
        .child(actions);
    // Built before the chain below, which moves `cancel` into its own
    // handler for Escape.
    let centred = centred_popup(popup, {
        let close = cancel.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            });
        }
    });
    alert_dialog(&app.confirm_focus, cx)
        .open(true)
        .on_ok(move |_, window, cx| {
            let _ = confirm.update(cx, |this, cx| {
                this.confirm_delete(cx);
                this.apply_focus(window, cx);
            });
            false
        })
        .on_cancel(move |_, window, cx| {
            let _ = cancel.update(cx, |this, cx| {
                this.cancel_delete(cx);
                this.apply_focus(window, cx);
            });
            false
        })
        .popup(centred)
}

fn ai_setup_choice_card(
    id: &'static str,
    title: &'static str,
    desc: &'static str,
    badge: Option<&'static str>,
    highlighted: bool,
    choice: AiSetupChoice,
    cx: &Context<'_, Ruum>,
) -> Stateful<Div> {
    let theme = cx.omarchy().clone();
    div()
        .id(id)
        .debug_selector(move || id.into())
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(space::XS)
        .p(space::MD)
        .rounded(space::XS)
        .border_1()
        .border_color(if highlighted {
            theme.accent.opacity(0.65)
        } else {
            theme.control_border()
        })
        .bg(if highlighted {
            theme.accent.opacity(0.1)
        } else {
            theme.normal_fill()
        })
        .hover(|s| s.bg(theme.hover_fill()))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.confirm_ai_setup_choice(choice, cx);
            this.apply_focus(window, cx);
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(space::SM)
                .child(
                    div()
                        .text_size(text::TITLE)
                        .text_color(if highlighted {
                            theme.accent
                        } else {
                            theme.bright
                        })
                        .child(title),
                )
                .when_some(badge, |row, pill| {
                    row.child(
                        div()
                            .px(space::XS)
                            .py(space::XXS)
                            .rounded(space::XXS)
                            .bg(theme.accent.opacity(0.18))
                            .text_size(text::CAPTION)
                            .text_color(theme.accent)
                            .child(pill),
                    )
                }),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(desc),
        )
}

fn ai_setup_choice_dialog(
    app: &Ruum,
    cx: &mut Context<'_, Ruum>,
) -> Option<impl IntoElement> {
    let _modal = app.ai_setup_choice_modal.as_ref()?;
    let locale = app.locale;
    let cancel = cx.entity().downgrade();

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(space::MD)
        .child(dialog_title(
            crate::i18n::pages::ai_setup_choice_title(locale),
            cx,
        ))
        .child(
            div()
                .debug_selector(|| "ai-setup-choice-close".into())
                .child(
                    gpui_omarchy::icon_button(
                        "ai-setup-choice-close",
                        IconName::Close,
                        crate::i18n::review::cancel(locale),
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.cancel_ai_setup_choice(cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                ),
        );

    let cards = div()
        .flex()
        .flex_col()
        .gap(space::SM)
        .child(ai_setup_choice_card(
            "ai-setup-choice-cloud",
            crate::i18n::pages::ai_setup_choice_cloud_title(locale),
            crate::i18n::pages::ai_setup_choice_cloud_desc(locale),
            Some(crate::i18n::pages::ai_setup_choice_recommended(locale)),
            true,
            AiSetupChoice::RuumCloud,
            cx,
        ))
        .child(ai_setup_choice_card(
            "ai-setup-choice-api",
            crate::i18n::pages::ai_setup_choice_api_title(locale),
            crate::i18n::pages::ai_setup_choice_api_desc(locale),
            None,
            false,
            AiSetupChoice::CustomApi,
            cx,
        ))
        .child(ai_setup_choice_card(
            "ai-setup-choice-cli",
            crate::i18n::pages::ai_setup_choice_cli_title(locale),
            crate::i18n::pages::ai_setup_choice_cli_desc(locale),
            None,
            false,
            AiSetupChoice::LocalCli,
            cx,
        ));

    let actions = div().flex().flex_row().justify_end().gap(space::SM).child(
        div()
            .debug_selector(|| "ai-setup-choice-cancel".into())
            .child(
                dialog_button(
                    "ai-setup-choice-cancel",
                    crate::i18n::review::cancel(locale),
                    ButtonVariant::Secondary,
                    cx,
                )
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.cancel_ai_setup_choice(cx);
                        this.apply_focus(window, cx);
                    },
                )),
            ),
    );

    let popup = div()
        .debug_selector(|| "ai-setup-choice-modal".into())
        .child(
            dialog_popup(cx)
                .w(size::AI_SETUP_MODAL)
                .max_w_full()
                .child(header)
                .child(dialog_description(
                    crate::i18n::pages::ai_setup_choice_desc(locale),
                    cx,
                ))
                .child(cards)
                .child(actions),
        );

    let centred = centred_popup(popup, {
        let close = cancel.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.cancel_ai_setup_choice(cx);
                this.apply_focus(window, cx);
            });
        }
    });

    Some(
        alert_dialog(&app.ai_setup_choice_focus, cx)
            .open(true)
            .on_cancel(move |_, window, cx| {
                let _ = cancel.update(cx, |this, cx| {
                    this.cancel_ai_setup_choice(cx);
                    this.apply_focus(window, cx);
                });
                false
            })
            .popup(centred),
    )
}

fn billing_modal_dialog(
    app: &Ruum,
    cx: &mut Context<'_, Ruum>,
) -> Option<impl IntoElement> {
    use crate::state::BillingModalStep;

    let modal = app.billing_modal.as_ref()?;
    let locale = app.locale;
    let theme = cx.omarchy().clone();
    let close = cx.entity().downgrade();

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(space::MD)
        .child(dialog_title(
            crate::i18n::pages::cloud_billing_modal_title(locale),
            cx,
        ))
        .child(
            div().debug_selector(|| "cloud-billing-close".into()).child(
                gpui_omarchy::icon_button(
                    "cloud-billing-close",
                    IconName::Close,
                    crate::i18n::review::cancel(locale),
                    ButtonVariant::Secondary,
                    cx,
                )
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.close_billing_modal(cx);
                        this.apply_focus(window, cx);
                    },
                )),
            ),
        );

    let body = billing_modal_body(app, modal, locale, &theme, cx);

    let confirm_disabled = modal.loading_plans
        || modal.plans_unavailable
        || modal.selected_sku_id.is_none()
        || modal.creating_order;

    let actions = div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(space::SM)
        .when(
            modal.step == BillingModalStep::Checkout
                && modal.creating_order
                && modal.active_order.is_none(),
            |row| {
                row.child(
                    div()
                        .debug_selector(|| "cloud-billing-back-plans".into())
                        .child(
                            dialog_button(
                                "cloud-billing-back-plans",
                                crate::i18n::pages::cloud_billing_back_to_plans(
                                    locale,
                                ),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.back_to_billing_plans(cx);
                                    this.apply_focus(window, cx);
                                },
                            )),
                        ),
                )
            },
        )
        .child(
            dialog_button(
                "cloud-billing-dismiss",
                crate::i18n::review::cancel(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_billing_modal(cx);
                this.apply_focus(window, cx);
            })),
        )
        .when(modal.step == BillingModalStep::SelectPlan, |row| {
            row.child(
                div()
                    .debug_selector(|| "cloud-billing-confirm-btn".into())
                    .child(
                        dialog_button(
                            "cloud-billing-confirm-btn",
                            crate::i18n::pages::cloud_billing_confirm(locale),
                            ButtonVariant::Primary,
                            cx,
                        )
                        .disabled(confirm_disabled)
                        .when(
                            !confirm_disabled,
                            |btn| {
                                btn.on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.confirm_billing_plan(cx);
                                        this.apply_focus(window, cx);
                                    },
                                ))
                            },
                        ),
                    ),
            )
        });

    let popup = div().debug_selector(|| "cloud-billing-modal".into()).child(
        dialog_popup(cx)
            .w(size::CLOUD_BILLING_MODAL)
            .max_w_full()
            .child(header)
            .child(dialog_description(
                crate::i18n::pages::cloud_billing_modal_desc(locale),
                cx,
            ))
            .child(body)
            .child(actions),
    );

    let centred = centred_popup(popup, {
        let close_outside = close.clone();
        move |_, window, cx| {
            let _ = close_outside.update(cx, |this, cx| {
                this.close_billing_modal(cx);
                this.apply_focus(window, cx);
            });
        }
    });

    Some(
        alert_dialog(&app.billing_focus, cx)
            .open(true)
            .on_cancel(move |_, window, cx| {
                let _ = close.update(cx, |this, cx| {
                    this.close_billing_modal(cx);
                    this.apply_focus(window, cx);
                });
                false
            })
            .popup(centred),
    )
}

fn billing_active_sku_summary(
    sku: &ruum_core::cloud_client::ChargingOption,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id("cloud-billing-active-sku")
        .debug_selector(|| "cloud-billing-active-sku".into())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(space::MD)
        .py(space::SM)
        .border_1()
        .border_color(theme.divider())
        .bg(theme.inset)
        .child(
            div()
                .text_size(text::BODY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.bright)
                .child(sku.display_name.clone()),
        )
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.accent)
                .child(sku.price.clone()),
        )
}

fn billing_modal_body(
    app: &Ruum,
    modal: &crate::state::BillingModalState,
    locale: crate::i18n::Locale,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Div {
    use crate::state::BillingModalStep;

    let mut body = div().flex().flex_col().gap(space::MD);

    match modal.step {
        BillingModalStep::SelectPlan => {
            if modal.loading_plans {
                return body.child(
                    div()
                        .id("cloud-billing-loading")
                        .debug_selector(|| "cloud-billing-loading".into())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::SM)
                        .p(space::MD)
                        .border_1()
                        .border_color(theme.divider())
                        .bg(theme.inset)
                        .text_size(text::BODY)
                        .text_color(theme.secondary)
                        .child(crate::rail_pages::spinning_loader(
                            "cloud-billing-loading-spin",
                            theme.accent,
                        ))
                        .child(
                            crate::i18n::pages::cloud_billing_loading_plans(
                                locale,
                            ),
                        ),
                );
            }

            if modal.plans_unavailable {
                return body.child(
                    div()
                        .id("cloud-billing-unavailable")
                        .debug_selector(|| "cloud-billing-unavailable".into())
                        .flex()
                        .flex_col()
                        .gap(space::SM)
                        .p(space::MD)
                        .border_1()
                        .border_color(theme.warning.opacity(0.5))
                        .bg(theme.warning.opacity(0.08))
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.warning)
                                .child(
                                    crate::i18n::pages::cloud_billing_unavailable_notice(
                                        locale,
                                    ),
                                ),
                        )
                        .child(
                            div().flex().flex_row().justify_end().child(
                                button(
                                    "cloud-billing-retry-btn",
                                    crate::i18n::pages::cloud_billing_retry(
                                        locale,
                                    ),
                                    ButtonVariant::Secondary,
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.retry_billing_plans(cx);
                                        this.apply_focus(window, cx);
                                    },
                                )),
                            ),
                        ),
                );
            }

            if let Some(plans) = modal.plans.as_ref() {
                body = body
                    .child(billing_plans_list(modal, plans, locale, theme, cx));
            }
        }
        BillingModalStep::Checkout => {
            if let Some(order) = modal.active_order.as_ref() {
                body = body.child(billing_qr_checkout_view(
                    app, modal, order, locale, theme, cx,
                ));
            } else {
                if let Some(sku) = modal.active_sku.as_ref() {
                    body = body.child(billing_active_sku_summary(sku, theme));
                }
                if modal.creating_order {
                    body = body.child(
                        div()
                            .id("cloud-billing-creating-order")
                            .debug_selector(|| {
                                "cloud-billing-creating-order".into()
                            })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(space::SM)
                            .p(space::MD)
                            .border_1()
                            .border_color(theme.divider())
                            .bg(theme.inset)
                            .text_size(text::BODY)
                            .text_color(theme.secondary)
                            .child(crate::rail_pages::spinning_loader(
                                "cloud-billing-order-spin",
                                theme.accent,
                            ))
                            .child(
                                crate::i18n::pages::cloud_billing_creating_order(
                                    locale,
                                ),
                            ),
                    );
                }
            }
        }
    }

    if let Some(err) = modal.error.as_ref() {
        body = body.child(billing_error_box(err, modal, locale, theme, cx));
    }

    body
}

fn billing_error_box(
    err: &str,
    modal: &crate::state::BillingModalState,
    locale: crate::i18n::Locale,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Stateful<Div> {
    use crate::state::BillingModalStep;

    let can_retry = modal.step == BillingModalStep::SelectPlan
        && modal.plans.is_none()
        && modal.active_order.is_none();
    let can_retry_order = modal.step == BillingModalStep::Checkout
        && modal.active_order.is_none()
        && !modal.creating_order;

    div()
        .id("cloud-billing-error")
        .debug_selector(|| "cloud-billing-error".into())
        .flex()
        .flex_col()
        .gap(space::SM)
        .p(space::MD)
        .border_1()
        .border_color(theme.danger.opacity(0.5))
        .bg(theme.danger.opacity(0.08))
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.danger)
                .child(err.to_owned()),
        )
        .when(can_retry, |box_div| {
            box_div.child(
                div().flex().flex_row().justify_end().child(
                    button(
                        "cloud-billing-retry-btn",
                        crate::i18n::pages::cloud_billing_retry(locale),
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.retry_billing_plans(cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                ),
            )
        })
        .when(can_retry_order, |box_div| {
            let back_label =
                crate::i18n::pages::cloud_billing_back_to_plans(locale);
            let retry_label = crate::i18n::pages::cloud_billing_retry(locale);
            box_div.child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(space::SM)
                    .child(
                        div()
                            .debug_selector(|| {
                                "cloud-billing-back-plans".into()
                            })
                            .child(
                                button(
                                    "cloud-billing-back-plans",
                                    back_label,
                                    ButtonVariant::Secondary,
                                    cx,
                                )
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.back_to_billing_plans(cx);
                                        this.apply_focus(window, cx);
                                    }),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| {
                                "cloud-billing-retry-order-btn".into()
                            })
                            .child(
                                button(
                                    "cloud-billing-retry-order-btn",
                                    retry_label,
                                    ButtonVariant::Primary,
                                    cx,
                                )
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        if let Some(sku_id) = this
                                            .billing_modal
                                            .as_ref()
                                            .and_then(|m| {
                                                m.selected_sku_id.clone()
                                            })
                                        {
                                            this.purchase_billing_sku(
                                                sku_id, cx,
                                            );
                                        }
                                        this.apply_focus(window, cx);
                                    }),
                                ),
                            ),
                    ),
            )
        })
}

fn billing_plans_list(
    modal: &crate::state::BillingModalState,
    plans: &ruum_core::cloud_client::BillingPlansSnapshot,
    locale: crate::i18n::Locale,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Div {
    let mut list = div().flex().flex_col().gap(space::SM).child(
        div()
            .text_size(text::CAPTION)
            .text_color(theme.secondary)
            .child(crate::i18n::pages::cloud_billing_select_plan(locale)),
    );

    let uniform_policy = plans.uniform_usage_policy();
    if let Some(policy) = uniform_policy {
        list = list.child(
            div()
                .id("cloud-billing-usage-banner")
                .debug_selector(|| "cloud-billing-usage-banner".into())
                .px(space::MD)
                .py(space::SM)
                .border_1()
                .border_color(theme.divider())
                .bg(theme.inset)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::pages::cloud_billing_usage_shared(
                    policy.estimated_daily_analyses,
                    policy.estimated_monthly_analyses,
                    policy.soft_fallback_percent,
                    locale,
                )),
        );
    }

    for (idx, opt) in plans.charging_options.iter().enumerate() {
        let selected =
            modal.selected_sku_id.as_deref() == Some(opt.sku_id.as_str());
        let sku_id = opt.sku_id.clone();
        let period_pill = opt
            .duration_period
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| {
                crate::i18n::pages::cloud_billing_duration_label(p, locale)
            });
        let expanded_policy = if uniform_policy.is_none() && selected {
            opt.usage_policy.as_ref().or(plans.usage_policy.as_ref())
        } else {
            None
        };

        let card = div()
            .id(("cloud-billing-sku", idx))
            .debug_selector(move || format!("cloud-billing-sku-{idx}"))
            .flex()
            .flex_col()
            .gap(space::XS)
            .px(space::MD)
            .py(space::SM)
            .border_1()
            .border_color(if selected {
                theme.accent
            } else {
                theme.divider()
            })
            .bg(if selected {
                theme.accent.opacity(0.1)
            } else {
                theme.inset
            })
            .when(!modal.creating_order, |c| {
                c.cursor_pointer()
                    .hover(|s| s.border_color(theme.accent.opacity(0.75)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_billing_sku(sku_id.clone(), cx);
                    }))
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(space::MD)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(space::SM)
                            .child(
                                div()
                                    .text_size(text::BODY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.bright)
                                    .child(opt.display_name.clone()),
                            )
                            .when_some(period_pill, |row, pill| {
                                row.child(
                                    div()
                                        .px(space::XS)
                                        .py(space::XXS)
                                        .bg(theme.accent.opacity(0.16))
                                        .text_size(text::CAPTION)
                                        .text_color(theme.accent)
                                        .child(pill),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(text::TITLE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .child(opt.price.clone()),
                    ),
            )
            .when_some(expanded_policy, |card_div, policy| {
                card_div.child(
                    div()
                        .id(("cloud-billing-sku-limit", idx))
                        .debug_selector(move || {
                            format!("cloud-billing-sku-limit-{idx}")
                        })
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(
                            crate::i18n::pages::cloud_billing_usage_per_plan(
                                policy.estimated_daily_analyses,
                                policy.estimated_monthly_analyses,
                                policy.soft_fallback_percent,
                                locale,
                            ),
                        ),
                )
            });

        list = list.child(card);
    }

    list
}

fn billing_qr_checkout_view(
    app: &Ruum,
    modal: &crate::state::BillingModalState,
    order: &ruum_core::cloud_client::PurchaseOrderSnapshot,
    locale: crate::i18n::Locale,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Stateful<Div> {
    let safe_url = crate::state::select_safe_billing_browser_url(
        order.purchase_url.as_deref(),
        order.purchase_qr_code.as_deref(),
    );
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let expiry_hint =
        order.expires_at.filter(|exp| *exp > now_secs).map(|exp| {
            let mins = (exp - now_secs).div_ceil(60).max(1);
            crate::i18n::pages::cloud_billing_expiry_minutes(mins, locale)
        });
    let busy = modal.refreshing_status || app.cloud_refreshing;

    let mut box_div = div()
        .id("cloud-billing-qr-section")
        .debug_selector(|| "cloud-billing-qr-section".into())
        .flex()
        .flex_col()
        .gap(space::MD);

    if let Some(sku) = modal.active_sku.as_ref() {
        box_div = box_div.child(billing_active_sku_summary(sku, theme));
    }

    let mut qr_col = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(space::SM)
        .p(space::MD)
        .border_1()
        .border_color(theme.divider())
        .bg(theme.inset);

    if let Some(matrix) = modal.qr_matrix.as_ref() {
        qr_col = qr_col.child(crate::qr::qr_canvas(
            std::sync::Arc::clone(matrix),
            size::CLOUD_QR_CODE,
            "cloud-billing-qr-canvas",
        ));
    }

    qr_col = qr_col
        .child(
            div()
                .text_size(text::BODY)
                .text_color(theme.bright)
                .child(crate::i18n::pages::cloud_billing_scan_qr_hint(locale)),
        )
        .when_some(expiry_hint, |col, hint| {
            col.child(
                div()
                    .id("cloud-billing-expiry-hint")
                    .debug_selector(|| "cloud-billing-expiry-hint".into())
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(hint),
            )
        })
        .child(
            div()
                .id("cloud-billing-poll-status")
                .debug_selector(|| "cloud-billing-poll-status".into())
                .text_size(text::CAPTION)
                .text_color(if modal.polling_timed_out {
                    theme.warning
                } else {
                    theme.secondary
                })
                .child(if modal.polling_timed_out {
                    crate::i18n::pages::cloud_billing_poll_timed_out(locale)
                } else {
                    crate::i18n::pages::cloud_billing_polling_status(locale)
                }),
        );

    box_div = box_div.child(qr_col);

    if safe_url.is_none() {
        box_div = box_div.child(
            div()
                .id("cloud-billing-mobile-only-hint")
                .debug_selector(|| "cloud-billing-mobile-only-hint".into())
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::pages::cloud_billing_mobile_only_hint(
                    locale,
                )),
        );
    }

    box_div
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(space::SM)
                .child(
                    div()
                        .debug_selector(|| "cloud-billing-open-browser".into())
                        .child(
                            button(
                                "cloud-billing-open-browser",
                                crate::i18n::pages::cloud_billing_open_browser(
                                    locale,
                                ),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .disabled(safe_url.is_none())
                            .when(
                                safe_url.is_some(),
                                |btn| {
                                    btn.on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.open_billing_browser_url(cx);
                                        },
                                    ))
                                },
                            ),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "cloud-billing-support-btn".into())
                        .child(
                            button(
                                "cloud-billing-support-btn",
                                crate::i18n::pages::cloud_billing_support_btn(
                                    locale,
                                ),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.open_support_website(cx);
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "cloud-billing-refresh-btn".into())
                        .child(
                            crate::rail_pages::action_button_with_spinner(
                                "cloud-billing-refresh-btn",
                                "cloud-billing-refresh-spin",
                                crate::i18n::pages::cloud_billing_refresh_now(
                                    locale,
                                ),
                                busy,
                                ButtonVariant::Primary,
                                cx,
                            )
                            .disabled(busy)
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.refresh_billing_order_status(cx);
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "cloud-billing-back-plans".into())
                        .child(
                            button(
                                "cloud-billing-back-plans",
                                crate::i18n::pages::cloud_billing_back_to_plans(
                                    locale,
                                ),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.back_to_billing_plans(cx);
                                    this.apply_focus(window, cx);
                                },
                            )),
                        ),
                ),
        )
        .child(
            div()
                .id("cloud-billing-support-hint")
                .debug_selector(|| "cloud-billing-support-hint".into())
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::pages::cloud_billing_support_contact_hint(
                    locale,
                )),
        )
}

fn remote_connect_dialog(
    app: &Ruum,
    cx: &mut Context<'_, Ruum>,
) -> Option<impl IntoElement> {
    let modal = app.remote_connect_confirm.as_ref()?;
    let approve = cx.entity().downgrade();
    let deny = approve.clone();
    let popup = crate::rail_pages::remote_connect_confirm_card(
        modal,
        app.locale,
        |this, window, cx| {
            this.approve_remote_connect(cx);
            this.apply_focus(window, cx);
        },
        |this, window, cx| {
            this.deny_remote_connect(cx);
            this.apply_focus(window, cx);
        },
        cx,
    );
    let centred = centred_popup(popup, {
        let close = deny.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.deny_remote_connect(cx);
                this.apply_focus(window, cx);
            });
        }
    });
    Some(
        alert_dialog(&app.remote_connect_focus, cx)
            .open(true)
            .on_ok(move |_, window, cx| {
                let _ = approve.update(cx, |this, cx| {
                    this.approve_remote_connect(cx);
                    this.apply_focus(window, cx);
                });
                false
            })
            .on_cancel(move |_, window, cx| {
                let _ = deny.update(cx, |this, cx| {
                    this.deny_remote_connect(cx);
                    this.apply_focus(window, cx);
                });
                false
            })
            .popup(centred),
    )
}

fn script_generated_dialog(
    app: &Ruum,
    cx: &mut Context<'_, Ruum>,
) -> Option<impl IntoElement> {
    let dialog = app.generated_script_dialog.as_ref()?;
    let locale = app.locale;
    let title = crate::i18n::pages::script_generated_title(locale);
    let desc = crate::i18n::pages::script_generated_desc(
        &dialog.alias,
        dialog.item_count,
        &human_bytes(dialog.reclaim_bytes),
        &dialog.script_path.display().to_string(),
        locale,
    );
    let profile_id_run = dialog.profile_id.clone();
    let script_path_run = dialog.script_path.clone();
    let script_path_reveal = dialog.script_path.clone();
    let actions = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .justify_end()
        .gap(space::SM)
        .child(
            div().debug_selector(|| "script-dialog-later".into()).child(
                dialog_button(
                    "script-dialog-later",
                    crate::i18n::pages::script_run_later(locale),
                    ButtonVariant::Secondary,
                    cx,
                )
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.close_generated_script_dialog(cx);
                        this.apply_focus(window, cx);
                    },
                )),
            ),
        )
        .child(
            div()
                .debug_selector(|| "script-dialog-reveal".into())
                .child(
                    dialog_button(
                        "script-dialog-reveal",
                        crate::i18n::pages::script_reveal_file(locale),
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.reveal_cleanup_script(&script_path_reveal, cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                ),
        )
        .child(
            div()
                .debug_selector(|| "script-dialog-run-terminal".into())
                .child(
                    dialog_button(
                        "script-dialog-run-terminal",
                        crate::i18n::pages::script_run_in_terminal(locale),
                        ButtonVariant::Primary,
                        cx,
                    )
                    .on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.execute_cleanup_script_in_terminal(
                                &profile_id_run,
                                &script_path_run,
                                cx,
                            );
                            this.close_generated_script_dialog(cx);
                            this.apply_focus(window, cx);
                        },
                    )),
                ),
        );

    let popup = div()
        .id("script-generated-dialog")
        .debug_selector(|| "script-generated-dialog".into())
        .child(
            dialog_popup(cx)
                .child(dialog_title(title, cx))
                .child(dialog_description(desc, cx))
                .child(actions),
        );
    let close = cx.entity().downgrade();
    let centred = centred_popup(popup, {
        let close = close.clone();
        move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.close_generated_script_dialog(cx);
                this.apply_focus(window, cx);
            });
        }
    });
    Some(
        alert_dialog(&app.confirm_focus, cx)
            .open(true)
            .on_cancel(move |_, window, cx| {
                let _ = close.update(cx, |this, cx| {
                    this.close_generated_script_dialog(cx);
                    this.apply_focus(window, cx);
                });
                false
            })
            .popup(centred),
    )
}

// ── explore ─────────────────────────────────────────────────────────────

fn explore(
    app: &mut Ruum,
    window: &mut Window,
    cx: &mut Context<'_, Ruum>,
) -> Div {
    let theme = cx.omarchy().clone();
    let locale = app.locale;
    if app.awaiting_root {
        return div()
            .debug_selector(|| "choose-root-idle".into())
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(space::LG)
            .p(space::XXL)
            .child(
                div()
                    .text_size(text::HEADING)
                    .child(crate::i18n::explore::idle_title(locale)),
            )
            .child(
                div()
                    .text_color(theme.secondary)
                    .child(crate::i18n::explore::idle_subtitle(locale)),
            )
            .child(
                button(
                    "choose-source",
                    crate::i18n::explore::choose_source_button(locale),
                    ButtonVariant::Primary,
                    cx,
                )
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.open_volumes(cx);
                        this.apply_focus(window, cx);
                    },
                )),
            );
    }
    let mosaic: Mosaic = app.prepare();
    let width_rems = window.viewport_size().width.as_f32() / app.rem;
    // The panel is where the selection, the marks and the disk live; it
    // only gives way when the mosaic would be too narrow to read.
    let panel = app.show_selection && width_rems >= PANEL_SHOWN_REMS;
    if panel && let Some(path) = selection_checkout(app) {
        app.ensure_git(&path, cx);
    }

    let viewport = if app.tree().is_none() {
        // The first walk takes long enough that an empty viewport
        // would look broken; count the work with the loading panel instead.
        scanning_panel(app, &theme, cx).into_any_element()
    } else {
        treemap_view::mosaic(mosaic, app, window, cx).into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(top_bar(app, &theme, window, cx))
        .child(
            div()
                .id("explore-body")
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                // The panel's handle starts the drag; the width follows the
                // pointer from here, wherever it goes in the window.
                .on_drag_move(cx.listener(
                    |this, event: &DragMoveEvent<PanelDrag>, window, cx| {
                        this.panel_rems = panel_width(
                            event.event.position.x.as_f32(),
                            window.viewport_size().width.as_f32(),
                            this.rem,
                        );
                        cx.notify();
                    },
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .child(trail_and_legend(app, &theme, cx))
                        .children(stale_tree_banner(app, &theme, cx))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_h_0()
                                .px(space::LG)
                                .pb(space::SM)
                                .child(viewport),
                        ),
                )
                .children(panel.then(|| side_panel(app, &theme, cx))),
        )
        .child(key_bar(app, &theme, window, cx))
}

/// Non-blocking banner shown on Explore after a file cleanup while the
/// pre-cleanup snapshot remains on screen waiting for a manual rescan.
fn stale_tree_banner(
    app: &Ruum,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Option<Div> {
    if !app.tree_stale
        || app.stale_banner_dismissed
        || app.tree().is_none()
        || app.is_scanning_any()
    {
        return None;
    }
    let locale = app.locale;
    let highlight = palette::highlight(theme);
    Some(
        div()
            .debug_selector(|| "explore-stale-banner".into())
            .flex()
            .flex_row()
            .items_center()
            .gap(space::SM)
            .mx(space::LG)
            .mb(space::SM)
            .px(space::MD)
            .py(space::XS)
            .rounded(space::XXS)
            .bg(theme.surface)
            .border_1()
            .border_color(highlight.opacity(0.45))
            .child(
                gpui_omarchy::icon(IconName::Info)
                    .size(icon::SM)
                    .flex_shrink_0()
                    .text_color(highlight),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(crate::i18n::explore::stale_banner_note(locale)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .debug_selector(|| "stale-banner-rescan".into())
                    .child(
                        button(
                            "stale-banner-rescan",
                            crate::i18n::explore::stale_banner_rescan(locale),
                            ButtonVariant::Secondary,
                            cx,
                        )
                        .tab_stop(false)
                        .on_click(cx.listener(
                            |this, _, window, cx| {
                                this.start_scan(cx);
                                this.apply_focus(window, cx);
                            },
                        )),
                    ),
            )
            .child(with_tooltip(
                div()
                    .id("stale-banner-dismiss")
                    .debug_selector(|| "stale-banner-dismiss".into())
                    .flex_shrink_0()
                    .cursor_pointer()
                    .p(space::XXS)
                    .rounded(space::XXS)
                    .hover(|s| s.bg(theme.normal_fill()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dismiss_stale_banner(cx);
                    }))
                    .child(
                        gpui_omarchy::icon(IconName::Close)
                            .size(icon::SM)
                            .text_color(theme.secondary),
                    ),
                crate::i18n::explore::stale_banner_dismiss_tooltip(locale),
            )),
    )
}

/// The selection, when it is a checkout git can say something about.
fn selection_checkout(app: &Ruum) -> Option<std::path::PathBuf> {
    if app.remote.is_some() {
        return None;
    }
    let target = app.action_target()?;
    let node = app.node_at(&target)?;
    if !node.is_dir() {
        return None;
    }
    let path = app.path_at(&target)?;
    crate::git::is_checkout(&path).then_some(path)
}

/// Width, in rem, below which the side panel gives the mosaic its room.
const PANEL_SHOWN_REMS: f32 = 52.0;

/// What the panel handle drags. The width itself lives in the app state.
#[derive(Clone, Copy, Debug)]
struct PanelDrag;

/// A drag needs a view to draw under the pointer; resizing draws nothing.
struct NoGhost;

impl gpui_kit::Render for NoGhost {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        div()
    }
}

// ── top bar ─────────────────────────────────────────────────────────────

/// The app, what the whole scan found, and the controls that decide what
/// is measured, on the edge they own.
fn top_bar(
    app: &Ruum,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Ruum>,
) -> Div {
    let nav = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_1()
        .min_w(size::TOP_BAR_NAV_MIN)
        .overflow_hidden()
        .child(
            div().flex_shrink_0().child(with_tooltip(
                logo(theme).id("choose-source").cursor_pointer().on_click(
                    cx.listener(|this, _, window, cx| {
                        this.open_volumes(cx);
                        this.apply_focus(window, cx);
                    }),
                ),
                crate::i18n::explore::logo_tooltip(app.locale),
            )),
        )
        .child(host_tabs_strip(app, theme, cx))
        // Where you are is navigation, and it belongs to the whole window.
        .child(trail(app, theme, cx))
        .child(switch_root_button(app, cx))
        .child(rescan_button(app, cx))
        .child(explore_ai_button(app, cx))
        .when(
            app.remote.is_some()
                && matches!(
                    app.docker,
                    ruum_core::docker_adapter::DockerProbeStatus::Available(_)
                ),
            |bar| bar.child(remote_docker_button(app, cx)),
        )
        .child(inline_filter(app, theme, window, cx));

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_x(space::MD)
        .gap_y(space::XS)
        .px(space::LG)
        .py(space::MD)
        .border_b_1()
        .border_color(theme.divider())
        .child(nav)
        .child(view_settings(app, window, cx))
}

/// Horizontally scrollable host tag strip (`Local` unclosable + connected SSH
/// server tabs with close buttons).
fn host_tabs_strip(
    app: &Ruum,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Stateful<Div> {
    let mut strip = div()
        .id("host-tabs")
        .debug_selector(|| "host-tabs".into())
        .min_w_0()
        .max_w(size::HOST_TABS_MAX)
        .overflow_x_scroll()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::XS);

    let mut ssh_idx = 0usize;
    for tab in &app.host_tabs {
        let active = app.active_host_tab == tab.key;
        let is_local = tab.key == HostTabKey::Local;
        let tab_label: SharedString = if is_local {
            crate::i18n::explore::host_tab_local(app.locale).into()
        } else {
            tab.label.clone().into()
        };
        let selector_name = if is_local {
            "host-tab-local".to_owned()
        } else {
            let name = format!("host-tab-{ssh_idx}");
            name
        };
        let sel_clone = selector_name.clone();
        let click_key = tab.key.clone();
        let tab_icon = if is_local {
            IconName::HardDrive
        } else {
            IconName::Network
        };

        let mut pill = div()
            .id(SharedString::from(selector_name))
            .debug_selector(move || sel_clone)
            .cursor_pointer()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::XS)
            .px(space::SM)
            .py(space::XXS)
            .border_1()
            .border_color(if active {
                theme.accent
            } else {
                theme.divider()
            })
            .bg(if active {
                theme.selected_fill()
            } else {
                theme.normal_fill()
            })
            .text_size(text::CAPTION)
            .text_color(if active {
                theme.bright
            } else {
                theme.secondary
            })
            .hover(|s| s.bg(theme.hover_fill()).text_color(theme.bright))
            .child(gpui_omarchy::icon(tab_icon).size(icon::SM).text_color(
                if active {
                    theme.accent
                } else {
                    theme.secondary
                },
            ))
            .child(tab_label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.switch_host_tab(click_key.clone(), cx);
            }));

        if !is_local {
            let close_id = format!("host-tab-close-{ssh_idx}");
            let close_sel = close_id.clone();
            let close_key = tab.key.clone();
            let close_btn = with_tooltip(
                div()
                    .id(SharedString::from(close_id))
                    .debug_selector(move || close_sel)
                    .cursor_pointer()
                    .p(space::XXS)
                    .hover(|s| s.bg(theme.danger.opacity(0.18)))
                    .child(
                        gpui_omarchy::icon(IconName::Close)
                            .size(icon::SM)
                            .text_color(theme.secondary),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_host_tab(&close_key, cx);
                    })),
                crate::i18n::explore::close_host_tab_tooltip(app.locale),
            );
            pill = pill.child(close_btn);
            ssh_idx += 1;
        }

        strip = strip.child(pill);
    }

    strip
}

/// The trail, from `/`. Above the scanned root, a crumb widens the scan;
/// in the tree, it goes there, and its ▾ lists its siblings to jump to.
/// A deep trail keeps its first two steps and its last four.
fn trail(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let steps = app.breadcrumbs();
    let last = steps.len().saturating_sub(1);
    let widening = app.is_scanning_local() && app.scan_root != app.root_path;
    let hidden = if steps.len() > TRAIL_STEPS {
        2..steps.len() - (TRAIL_STEPS - 3)
    } else {
        0..0
    };
    // Short of room, the trail gives up its start, never the crumb you are
    // in and its menu: content packed to the end overflows to the left.
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(space::XXS)
        .min_w_0()
        .overflow_hidden();
    for (index, (label, step)) in steps.into_iter().enumerate() {
        if hidden.contains(&index) {
            if index == hidden.start {
                row = row.child(separator_glyph(theme)).child(
                    div()
                        .px(space::XS)
                        .text_color(theme.secondary.opacity(0.6))
                        .child("…"),
                );
            }
            continue;
        }
        // The root is its own separator: "/" then "home", not "/ / home".
        if index > 1 {
            row = row.child(separator_glyph(theme));
        }
        let id = ElementId::Name(SharedString::from(format!("crumb-{index}")));
        let crumb = match step {
            Crumb::Above(path) => {
                let pending = widening && app.scan_root == path;
                with_tooltip(
                    widgets::crumb(id, label, false, cx)
                        .text_color(if pending {
                            palette::highlight(theme)
                        } else {
                            theme.secondary.opacity(0.7)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.widen_to(path.clone(), cx);
                        })),
                    crate::i18n::explore::crumb_widen_tooltip(app.locale),
                )
                .into_any_element()
            }
            Crumb::Tree(path) => {
                tree_crumb(app, theme, id, label, path, index == last, cx)
            }
        };
        row = row.child(crumb);
    }
    row
}

/// Steps a trail shows before it folds its middle into an ellipsis.
const TRAIL_STEPS: usize = 7;

/// The platform's path separator, so the trail reads like the paths shown
/// elsewhere: `/` here, `\` on Windows.
fn separator_glyph(theme: &Theme) -> Div {
    div()
        .text_color(theme.secondary.opacity(0.5))
        .text_size(text::BODY)
        .child(std::path::MAIN_SEPARATOR_STR)
}

/// A crumb in the tree. Its label goes there (the current one opens the
/// menu instead, being there already); its ▾ opens the sibling menu.
fn tree_crumb(
    app: &Ruum,
    theme: &Theme,
    id: ElementId,
    label: String,
    path: Vec<usize>,
    current: bool,
    cx: &Context<'_, Ruum>,
) -> gpui_kit::AnyElement {
    let Some((&index, parent)) = path.split_last() else {
        // The scanned root: clicking while at root opens the unified directory
        // / mount picker modal; from a deeper directory it ascends to root.
        let chip = widgets::crumb(id, label, current, cx)
            .debug_selector(|| "crumb-scan-root".into())
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                if current {
                    this.open_volumes(cx);
                } else {
                    this.go_to(Vec::new(), cx);
                }
            }));
        return if current {
            with_tooltip(
                chip,
                crate::i18n::explore::crumb_switch_root_tooltip(app.locale),
            )
            .into_any_element()
        } else {
            chip.into_any_element()
        };
    };
    let parent = parent.to_vec();
    let open = app
        .crumb_menu
        .as_ref()
        .is_some_and(|menu| menu.parent == parent && menu.current == index);
    let chevron_path = path.clone();
    let label_path = path;
    let chip = div()
        .flex()
        .flex_row()
        .items_center()
        .when(current || open, |this| this.bg(theme.hover_fill()))
        .child(widgets::crumb(id.clone(), label, current, cx).on_click(
            cx.listener(move |this, _, _, cx| {
                if current {
                    this.open_crumb_menu(&label_path, cx);
                } else {
                    this.go_to(label_path.clone(), cx);
                }
            }),
        ))
        .child(
            div()
                .id(ElementId::Name(format!("{id}-menu").into()))
                .debug_selector({
                    let name = format!("{id}-menu");
                    move || name
                })
                .px(space::XS)
                .py(space::XXS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .hover(|style| {
                    style.bg(theme.hover_fill()).text_color(theme.bright)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.crumb_menu.is_some() {
                        this.crumb_menu = None;
                        cx.notify();
                    } else {
                        this.open_crumb_menu(&chevron_path, cx);
                    }
                }))
                .child("▾"),
        );
    div()
        .flex()
        .flex_col()
        .child(chip)
        .when(open, |this| {
            this.child(
                deferred(
                    anchored()
                        .snap_to_window_with_margin(px(8.))
                        .offset(gpui_kit::point(px(0.), px(4.)))
                        .child(sibling_menu(app, theme, &parent, cx)),
                )
                .with_priority(2),
            )
        })
        .into_any_element()
}

/// The siblings of a crumb, largest first, with a share bar in each one's
/// colour and its size: a sideways jump without going up first.
fn sibling_menu(
    app: &Ruum,
    theme: &Theme,
    parent: &[usize],
    cx: &Context<'_, Ruum>,
) -> impl IntoElement {
    let (rows, more) = app.siblings(parent);
    let menu = app.crumb_menu.clone();
    let largest = rows.first().map_or(1, |row| row.value.max(1));
    let parent_name = app.node_at(parent).map_or_else(String::new, |node| {
        if parent.is_empty() {
            crate::marks::display_path(&app.root_path, app.home.as_deref())
        } else {
            node.name.to_string()
        }
    });
    let metric = app.options.metric;
    let mut panel = div()
        .id("sibling-menu")
        .debug_selector(|| "sibling-menu".into())
        .occlude()
        .flex()
        .flex_col()
        .w(size::SIBLING_MENU)
        .max_h(size::SIBLING_MENU_HEIGHT)
        .overflow_y_scroll()
        .p(space::XS)
        .bg(theme.surface)
        .border_1()
        .border_color(theme.control_border())
        .shadow_lg()
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.crumb_menu = None;
            cx.notify();
        }))
        .child(
            div()
                .px(space::SM)
                .py(space::XS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.8))
                .child(crate::i18n::explore::siblings_in(
                    &parent_name,
                    app.locale,
                )),
        );
    for (row_index, row) in rows.into_iter().enumerate() {
        let current =
            menu.as_ref().is_some_and(|menu| menu.current == row.index);
        let highlighted = menu
            .as_ref()
            .is_some_and(|menu| menu.highlighted == row_index);
        let parent = parent.to_vec();
        let accent = palette::category_accent(theme, row.category);
        let value = match metric {
            Metric::Bytes => human_bytes(row.value),
            Metric::Files => widgets::human_count(row.value),
        };
        panel = panel.child(
            div()
                .id(ElementId::Name(format!("sibling-{row_index}").into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(space::MD)
                .px(space::SM)
                .py(space::XS)
                .when(highlighted, |this| this.bg(theme.hover_fill()))
                .hover(|style| style.bg(theme.hover_fill()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.choose_sibling(&parent, row.index, cx);
                    window.focus(&this.focus, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(text::BODY)
                        .text_color(if row.is_dir {
                            theme.bright
                        } else {
                            theme.foreground
                        })
                        .when(current, |this| {
                            this.font_weight(FontWeight::BOLD)
                        })
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(row.name),
                )
                .child(div().flex_shrink_0().w(size::ROW_BAR).child(
                    widgets::bar(row.value as f32 / largest as f32, accent, cx),
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(size::SIZE_LANE)
                        .flex()
                        .justify_end()
                        .text_size(text::BODY)
                        .text_color(theme.secondary)
                        .child(value),
                ),
        );
    }
    if more > 0 {
        panel = panel.child(
            div()
                .px(space::SM)
                .py(space::XS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.7))
                .child(crate::i18n::explore::more_smaller(more, app.locale)),
        );
    }
    panel
}

const LOGO_FRAME_AND_SLAB_SVG: &[u8] = br#"<svg
  xmlns="http://www.w3.org/2000/svg"
  viewBox="12 12 40 40"
  fill="currentColor"
>
  <path
    fill-rule="evenodd"
    d="M12 12H52V52H12V12ZM14 14V50H50V14H14Z"
  />
  <rect x="31" y="17" width="16" height="11" />
</svg>"#;

const LOGO_MONOLITH_SVG: &[u8] = br#"<svg
  xmlns="http://www.w3.org/2000/svg"
  viewBox="12 12 40 40"
  fill="currentColor"
>
  <rect x="17" y="17" width="11" height="30" />
</svg>"#;

const LOGO_WATCHDOG_SVG: &[u8] = br#"<svg
  xmlns="http://www.w3.org/2000/svg"
  viewBox="12 12 40 40"
  fill="currentColor"
>
  <path
    fill-rule="evenodd"
    d="M31 31H47V47H31V31ZM33 33V45H45V33H33Z"
  />
  <rect x="35" y="35" width="8" height="8" />
</svg>"#;

/// The C1 Machined Monolith mark and the name.
fn logo(theme: &Theme) -> Div {
    let layer = |data, color| {
        svg()
            .data(data)
            .absolute()
            .inset_0()
            .size_full()
            .text_color(color)
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .child(
            div()
                .relative()
                .size(icon::LG)
                .flex_shrink_0()
                .child(layer(LOGO_FRAME_AND_SLAB_SVG, theme.secondary))
                .child(layer(LOGO_MONOLITH_SVG, theme.bright))
                .child(layer(LOGO_WATCHDOG_SVG, palette::highlight(theme))),
        )
        .child(
            div()
                .text_size(text::HEADING)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child("ruum"),
        )
}

/// How the mosaic is measured and drawn, as real controls with visible state.
///
/// Every control hands the keyboard straight back to the treemap: arrows,
/// Space and Enter belong to the tiles, and a settings click must not quietly
/// capture them.
fn view_settings(
    app: &Ruum,
    window: &mut Window,
    cx: &mut Context<'_, Ruum>,
) -> Div {
    let locale = app.locale;
    let focus = app.focus.clone();
    let entity = cx.entity().downgrade();

    let mode = {
        let entity = entity.clone();
        let focus = focus.clone();
        button_group(
            "mode",
            vec![
                ChoiceItem::new("size", crate::i18n::explore::mode_size(locale)),
                ChoiceItem::new(
                    "files",
                    crate::i18n::explore::mode_files(locale),
                ),
                ChoiceItem::new("age", crate::i18n::explore::mode_age(locale)),
            ],
            Some(app.mode_index()),
            move |index, window, cx| {
                let _ = entity.update(cx, |this, cx| this.set_mode(index, cx));
                window.focus(&focus, cx);
            },
            window,
            cx,
        )
        .w(size::RANKING_CHOICE)
        // Tighter than a standalone group, so the segmented control shares
        // the checkboxes' height and centre line.
        .p(space::XXS)
    };

    let check = |on: bool| {
        if on {
            CheckboxState::Checked
        } else {
            CheckboxState::Unchecked
        }
    };
    let hidden = {
        let entity = entity.clone();
        let focus = focus.clone();
        checkbox(
            "hidden",
            crate::i18n::explore::hidden_files(locale),
            check(app.options.include_hidden),
            cx,
        )
        .tab_stop(false)
        .on_change(move |_, _, window, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.options.include_hidden = !this.options.include_hidden;
                this.start_scan(cx);
            });
            window.focus(&focus, cx);
        })
    };
    let apparent = {
        checkbox(
            "apparent",
            crate::i18n::explore::apparent_size(locale),
            check(app.options.apparent_size),
            cx,
        )
        .tab_stop(false)
        .on_change(move |_, _, window, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.options.apparent_size = !this.options.apparent_size;
                this.start_scan(cx);
            });
            window.focus(&focus, cx);
        })
    };

    let theme = cx.omarchy().clone();
    // Back and forward through the directories visited, beside the choices
    // that change how the one on screen is drawn.
    let travel = |id: &'static str,
                  label: &'static str,
                  enabled: bool,
                  back: bool,
                  go: fn(&mut Ruum, &mut Context<'_, Ruum>),
                  cx: &mut Context<'_, Ruum>| {
        let shown = app.history_hover == Some(back);
        div()
            .id(ElementId::Name(format!("{id}-hover").into()))
            .debug_selector(move || id.into())
            .relative()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                // Leaving one button can be reported after entering the
                // other; only the button that owns the card takes it away.
                if *hovered {
                    this.history_hover = Some(back);
                } else if this.history_hover == Some(back) {
                    this.history_hover = None;
                }
                cx.notify();
            }))
            .child(
                button(id, label, ButtonVariant::Secondary, cx)
                    .tab_stop(false)
                    .disabled(!enabled)
                    // Borderless: glyphs on the bar, not controls in a
                    // frame. Hover keeps the fill but not the outline it
                    // would add.
                    .hover(|style| {
                        style
                            .bg(theme.hover_fill())
                            .border_color(theme.foreground.opacity(0.))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        go(this, cx);
                        window.focus(&this.focus, cx);
                    })),
            )
            .when(shown, |this| {
                // Anchored to a holder pinned at the button's bottom edge, so
                // the card hangs below it and never covers it; deferred so it
                // paints over the mosaic.
                this.child(
                    div().absolute().top_full().left_0().child(
                        deferred(
                            anchored()
                                .snap_to_window_with_margin(px(8.))
                                .offset(gpui_kit::point(px(0.), px(4.)))
                                .child(history_card(app, back, cx)),
                        )
                        .with_priority(2),
                    ),
                )
            })
    };
    let history = div()
        .flex()
        .flex_row()
        .items_center()
        .child(travel(
            "history-back",
            "<",
            app.can_go_back(),
            true,
            Ruum::go_back,
            cx,
        ))
        .child(travel(
            "history-forward",
            ">",
            app.can_go_forward(),
            false,
            Ruum::go_forward,
            cx,
        ));

    let depth = app.layout_options.max_depth;
    let stepper = |id: &'static str,
                   label: &'static str,
                   step: i32,
                   cx: &mut Context<'_, Ruum>| {
        button(id, label, ButtonVariant::Secondary, cx)
            .tab_stop(false)
            .disabled(if step < 0 { depth <= 1 } else { depth >= 6 })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.adjust_depth(step, cx);
                window.focus(&this.focus, cx);
            }))
    };
    let depth_control = with_tooltip(
        div()
            .id("depth")
            .flex()
            .flex_row()
            .items_center()
            .border_1()
            .border_color(theme.control_border())
            .child(
                div()
                    .px(space::SM)
                    .text_size(text::BODY)
                    .text_color(theme.foreground)
                    .child(crate::i18n::explore::depth_label(depth, locale)),
            )
            .child(stepper("depth-less", "\u{2212}", -1, cx))
            .child(stepper("depth-more", "+", 1, cx)),
        crate::i18n::explore::depth_tooltip(locale),
    );

    let panel_toggle = {
        let icon_name = if app.show_selection {
            IconName::PanelRightClose
        } else {
            IconName::PanelRightOpen
        };
        let tip = crate::i18n::explore::toggle_panel_tooltip(
            app.show_selection,
            locale,
        );
        div()
            .flex_shrink_0()
            .debug_selector(|| "toggle-side-panel".into())
            .child(with_tooltip(
                gpui_omarchy::icon_button(
                    "toggle-side-panel",
                    icon_name,
                    tip,
                    ButtonVariant::Secondary,
                    cx,
                )
                .tab_stop(false)
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.show_selection = !this.show_selection;
                        cx.notify();
                        window.focus(&this.focus, cx);
                    },
                )),
                tip,
            ))
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .child(history)
        .child(mode)
        .child(hidden)
        .child(apparent)
        .child(depth_control)
        .child(power_efficiency(app, cx))
        .child(panel_toggle)
}

/// How hard a scan may work, as a signal gauge framed like Depth; the
/// presets are in a menu built like the sibling menu, so the control costs
/// the bar no more than one button. Like the other settings, focus returns
/// to the treemap.
fn power_efficiency(app: &Ruum, cx: &Context<'_, Ruum>) -> Div {
    use crate::power::{self, PowerEfficiency};

    let locale = app.locale;
    let theme = cx.omarchy().clone();
    let cpus = app.cpu_threads;
    let threads = app.options.threads.max_threads.min(cpus);
    let name = app.power_choice.map_or_else(
        || crate::i18n::common::power_custom_name(locale),
        |preset| preset.name_in(locale),
    );
    let open = app.power_menu.is_some();
    let trigger = div()
        .id("power-efficiency")
        .debug_selector(|| "power-efficiency".into())
        .flex()
        .flex_row()
        .items_center()
        .border_1()
        .border_color(theme.control_border())
        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
            this.power_hover = *hovered;
            cx.notify();
        }))
        .child(
            button("power-toggle", "", ButtonVariant::Secondary, cx)
                .accessibility_label(
                    crate::i18n::explore::power_accessibility_label(
                        name, locale,
                    ),
                )
                .selected(open)
                .tab_stop(false)
                .child(widgets::signal(
                    PowerEfficiency::signal(threads, cpus),
                    cx,
                ))
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child("\u{25be}"),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_power_menu(cx);
                    window.focus(&this.focus, cx);
                })),
        );
    // An open menu says it all; the tooltip would only cover it.
    let trigger = if open {
        trigger
    } else {
        let workers = power::workers_in(threads, locale);
        with_tooltip(
            trigger,
            crate::i18n::explore::power_tooltip(
                name,
                &workers,
                cpus,
                cfg!(target_os = "macos"),
                locale,
            ),
        )
    };
    let mut control = div().relative().child(trigger);
    let Some(highlighted) = app.power_menu else {
        return control;
    };

    let mut menu = div()
        .id("power-menu")
        .debug_selector(|| "power-menu".into())
        .occlude()
        .flex()
        .flex_col()
        .w(size::POWER_MENU)
        .p(space::XS)
        .bg(theme.surface)
        .border_1()
        .border_color(theme.control_border())
        .shadow_lg()
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            if !this.power_hover {
                this.power_menu = None;
                cx.notify();
            }
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .px(space::SM)
                .py(space::XS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.8))
                .child(crate::i18n::explore::scan_workers_header(locale))
                .child(crate::i18n::explore::cpus_count(cpus, locale)),
        );
    for (index, preset) in PowerEfficiency::ALL.into_iter().enumerate() {
        let offered = preset.available(cpus);
        let current = app.power_choice == Some(preset);
        let count = preset.threads(cpus);
        let row = div()
            .id(preset.key())
            .debug_selector(move || preset.key().into())
            .flex()
            .flex_row()
            .items_center()
            .gap(space::MD)
            .px(space::SM)
            .py(space::XS)
            .when(index == highlighted && offered, |this| {
                this.bg(theme.hover_fill())
            })
            // The saved preset keeps its check wherever the highlight goes;
            // bold alone read as losing to the fill under the pointer.
            .child(div().flex_shrink_0().w(icon::SM).when(current, |this| {
                this.debug_selector(|| "power-check".into()).child(
                    gpui_omarchy::icon(gpui_omarchy::IconName::Check)
                        .size(icon::SM)
                        .text_color(theme.accent),
                )
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(text::BODY)
                    .text_color(theme.bright)
                    .when(current, |this| this.font_weight(FontWeight::BOLD))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(preset.name_in(locale)),
            )
            .child(div().flex_shrink_0().w(size::ROW_BAR).child(widgets::bar(
                count as f32 / cpus as f32,
                theme.accent,
                cx,
            )))
            .child(
                div()
                    .flex_shrink_0()
                    .w(size::SIZE_LANE)
                    .flex()
                    .justify_end()
                    .text_size(text::BODY)
                    .text_color(theme.secondary)
                    .child(power::workers_in(count, locale)),
            );
        // A preset this machine cannot tell apart from the one below it is
        // shown, so the scale stays the same everywhere, but not offered.
        let row = if offered {
            // The pointer moves the one highlight the arrows move, so two
            // filled rows never compete with the check.
            row.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.power_menu.is_some() {
                    this.power_menu = Some(index);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_power_efficiency(preset, cx);
                window.focus(&this.focus, cx);
            }))
        } else {
            let below = index
                .checked_sub(1)
                .and_then(|prev| PowerEfficiency::ALL.get(prev))
                .map_or("", |p| p.name_in(locale));
            with_tooltip(
                row.opacity(0.45),
                crate::i18n::explore::same_as_preset(below, cpus, locale),
            )
        };
        menu = menu.child(row);
    }
    control = control.child(
        div().absolute().top_full().right_0().child(
            deferred(
                // Hung from the gauge's right edge: the bar's last control,
                // so the menu opens inward rather than off the window.
                anchored()
                    .anchor(gpui_kit::Anchor::TopRight)
                    .snap_to_window_with_margin(px(8.))
                    .offset(gpui_kit::point(px(0.), px(4.)))
                    .child(menu),
            )
            .with_priority(2),
        ),
    );
    control
}

// ── trail and legend ────────────────────────────────────────────────────

/// Where you are, as a clickable trail, and what the colours mean, on one
/// row over the mosaic.
fn trail_and_legend(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::SM)
        .child(scan_totals(app, theme))
        .child(div().flex_1())
        .child(legend(app, theme, cx))
}

/// What the whole scan found, as one quiet line; unreadable paths are
/// flagged in the warning colour when there are any.
fn scan_totals(app: &Ruum, theme: &Theme) -> Div {
    let locale = app.locale;
    let tree = app.tree();
    let bytes = tree.map_or(app.progress.bytes, |node| node.bytes);
    let files = tree.map_or(app.progress.files, |node| node.files);
    let dirs = tree.map_or(app.progress.dirs, |node| u64::from(node.dirs));
    let errors = app.progress.errors;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_shrink_0()
        .text_size(text::CAPTION)
        .text_color(theme.secondary)
        .child(div().text_color(theme.foreground).child(human_bytes(bytes)))
        .child(crate::i18n::explore::scan_totals_counts(
            files, dirs, locale,
        ))
        .when(errors > 0, |this| {
            this.child(div().text_color(theme.warning).child(
                crate::i18n::explore::scan_totals_unreadable(errors, locale),
            ))
        })
}

/// The key to the colours: the categories, or the age ramp in age mode.
/// Clipped from the trailing end when the row runs out of room.
fn legend(app: &Ruum, theme: &Theme, cx: &App) -> Div {
    let locale = app.locale;
    let item = |swatch: Div, label: &'static str| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::XS)
            .flex_shrink_0()
            .child(swatch)
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(label),
            )
    };
    let mut lane = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .min_w_0()
        .overflow_hidden();
    if app.color_mode == ColorMode::Age {
        for bucket in 0..palette::AGE_BUCKETS.len() {
            lane = lane.child(item(
                widgets::swatch(palette::age_accent(theme, bucket)),
                palette::age_bucket_label(bucket, locale),
            ));
        }
    } else {
        for category in Category::LEGEND {
            lane = lane.child(item(
                widgets::swatch(palette::category_accent(theme, category)),
                category.label_in(locale),
            ));
        }
    }
    let ground = palette::category_fill(theme, Category::Other, 0);
    let hatch = cx.omarchy().bright.opacity(0.5);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .min_w_0()
        .overflow_hidden()
        .child(item(
            widgets::hatch_swatch(hatch, ground),
            crate::i18n::explore::legend_reclaimable(locale),
        ))
        .child(lane)
}

// ── side panel ──────────────────────────────────────────────────────────

/// Selection, worth a look, marked, and the disk: everything a decision
/// needs, next to the mosaic rather than under it.
fn side_panel(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let rule = || div().h(px(1.)).bg(theme.divider());
    // A hairline to look at, a wider strip to grab; double-click resets.
    let handle = div()
        .id("panel-handle")
        .debug_selector(|| "panel-handle".into())
        .absolute()
        .top_0()
        .bottom_0()
        .left(px(-3.))
        .w(px(6.))
        .cursor_col_resize()
        .hover(|style| style.bg(theme.accent.opacity(0.35)))
        .on_drag(PanelDrag, |_, _, _, cx| cx.new(|_| NoGhost))
        .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
            if event.click_count() >= 2 {
                this.panel_rems = PANEL_REMS;
                cx.notify();
            }
        }));
    div()
        .relative()
        .flex()
        .flex_col()
        .gap(space::LG)
        .w(Rems(app.panel_rems))
        .flex_shrink_0()
        .min_h_0()
        .px(space::LG)
        .py(space::LG)
        .border_l_1()
        .border_color(theme.divider())
        .bg(theme.surface)
        .child(handle)
        .child(selection_section(app, theme, cx))
        .child(rule())
        // The lists scroll; the selection above and the disk below stay put,
        // so the two numbers that matter never leave the screen.
        .child(
            div()
                .id("panel-lists")
                .flex()
                .flex_col()
                .gap(space::LG)
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(worth_section(app, theme, cx))
                .child(rule())
                .child(marked_section(app, theme, cx)),
        )
        .children(privacy_line(app, theme, cx))
        .children(administrator_line(app, theme, cx))
        .child(disk_section(app, theme, cx))
}

/// What the keys act on: its name and place, its size set large with its
/// share of the scan, when it was last written, what git says, and the two
/// things to do with it.
fn selection_section(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let section =
        div()
            .flex()
            .flex_col()
            .gap(space::MD)
            .child(widgets::eyebrow(
                crate::i18n::explore::panel::selection_eyebrow(locale),
                cx,
            ));
    let target = app.action_target().unwrap_or_else(|| app.crumbs.clone());
    let Some(node) = app.node_at(&target) else {
        return section.child(
            div()
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::selection_empty(locale)),
        );
    };
    let path = app.path_at(&target);
    let root_value = app.tree().map_or(0, |tree| tree.bytes);
    let marked = path.as_deref().is_some_and(|path| app.marks.contains(path));
    let removed = path
        .as_deref()
        .is_some_and(|path| app.is_path_removed(path));
    let covered_by = marks_ancestor(app, path.as_deref());
    let is_current_root = target == app.crumbs;
    let highlight = palette::highlight(theme);

    let identity = div()
        .flex()
        .flex_col()
        .gap(space::XS)
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .w(space::XS)
                        .h(text::HEADING)
                        .bg(palette::category_accent(theme, node.category)),
                )
                .child(
                    div()
                        .text_size(text::HEADING)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.bright)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(node.name.to_string()),
                ),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(path.as_deref().map_or_else(String::new, |path| {
                    crate::marks::display_path(path, app.home.as_deref())
                })),
        );

    let (number, unit) = match app.options.metric {
        Metric::Bytes => widgets::split_size(&human_bytes(node.bytes)),
        Metric::Files => (
            widgets::human_count(node.files),
            crate::i18n::explore::panel::unit_files(locale).into(),
        ),
    };
    let share = node.bytes as f32 / root_value.max(1) as f32;
    let measure = div()
        .flex()
        .flex_col()
        .gap(space::SM)
        .child(widgets::measure(
            number,
            text::DISPLAY,
            unit,
            text::TITLE,
            cx,
        ))
        .child(widgets::bar(share, highlight, cx));

    let fourth = if app.remote.is_none()
        && node.is_dir()
        && let Some(path) = &path
        && crate::git::is_checkout(path)
    {
        let value = match app.git.get(path) {
            Some(Some(state)) => state.summary_in(locale),
            Some(None) => crate::i18n::explore::panel::git_not_readable(locale)
                .to_string(),
            None => crate::i18n::explore::panel::git_asking(locale).to_string(),
        };
        let clean =
            matches!(app.git.get(path), Some(Some(state)) if state.is_clean());
        widgets::figure(
            crate::i18n::explore::panel::git_eyebrow(locale),
            value,
            if clean { theme.success } else { theme.bright },
            cx,
        )
    } else {
        let kind = node.reclaim.map_or_else(
            || node.category.label_in(locale).to_string(),
            |reason| {
                format!(
                    "{} \u{00b7} {}",
                    node.category.label_in(locale),
                    reason.label_in(locale)
                )
            },
        );
        widgets::figure(
            crate::i18n::explore::panel::kind_eyebrow(locale),
            kind,
            theme.bright,
            cx,
        )
    };
    let grid = div()
        .flex()
        .flex_col()
        .gap(space::MD)
        .child(
            div()
                .flex()
                .flex_row()
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    crate::i18n::explore::panel::of_scan_eyebrow(locale),
                    widgets::percent(node.bytes, root_value),
                    theme.bright,
                    cx,
                )))
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    crate::i18n::explore::panel::files_eyebrow(locale),
                    widgets::human_count(node.files),
                    theme.bright,
                    cx,
                ))),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .child(div().flex_1().min_w_0().child(widgets::figure(
                    crate::i18n::explore::panel::last_write_eyebrow(locale),
                    widgets::ago_in(
                        crate::state::now_seconds(),
                        node.modified,
                        locale,
                    ),
                    theme.bright,
                    cx,
                )))
                .child(div().flex_1().min_w_0().child(fourth)),
        );

    // Only states that change the decision earn a badge.
    let mut chips = Vec::new();
    if removed {
        chips.push(widgets::chip(
            crate::i18n::explore::panel::badge_removed(locale),
            theme.secondary,
            cx,
        ));
    }
    if marked {
        chips.push(widgets::chip(
            crate::i18n::explore::panel::badge_marked(locale),
            theme.danger,
            cx,
        ));
    }
    if let Some(ancestor) = &covered_by {
        chips.push(widgets::chip(
            crate::i18n::explore::panel::badge_goes_with(ancestor, locale),
            theme.danger,
            cx,
        ));
    }
    if node.read_error {
        chips.push(widgets::chip(
            crate::i18n::explore::panel::badge_partly_unreadable(locale),
            theme.warning,
            cx,
        ));
    }
    let badges = (!chips.is_empty()).then(|| {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(space::XS)
            .children(chips)
    });

    // Open is secondary: Enter already does it. Marking is the action this
    // tool exists for, so it takes the highlight.
    let mut actions = div().flex().flex_row().gap(space::SM);
    if !is_current_root {
        if node.is_dir() {
            let crumbs = target.clone();
            actions = actions.child(
                button(
                    "open",
                    crate::i18n::explore::panel::action_open(locale),
                    ButtonVariant::Outline,
                    cx,
                )
                .tab_stop(false)
                .flex_1()
                .justify_center()
                .on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.go_to(crumbs.clone(), cx);
                        window.focus(&this.focus, cx);
                    },
                )),
            );
        }
        if removed {
            actions = actions.child(
                button(
                    "mark",
                    crate::i18n::explore::panel::action_removed(locale),
                    ButtonVariant::Secondary,
                    cx,
                )
                .tab_stop(false)
                .flex_1()
                .justify_center()
                .disabled(true),
            );
        } else {
            // Inside a marked directory there is nothing to mark on its own: it
            // goes with that directory, so the button offers to keep it by
            // unmarking the directory instead.
            let ancestor =
                path.as_deref().and_then(|path| app.marked_ancestor(path));
            let crumbs = target;
            let label = match &ancestor {
                Some(ancestor) if !marked => {
                    crate::i18n::explore::panel::action_unmark_ancestor(
                        &short_name(ancestor),
                        locale,
                    )
                }
                _ if marked => {
                    crate::i18n::explore::panel::action_unmark(locale)
                        .to_string()
                }
                _ => {
                    crate::i18n::explore::panel::action_mark_for_removal(locale)
                        .to_string()
                }
            };
            let mark = button("mark", label, ButtonVariant::Primary, cx)
                .tab_stop(false)
                .flex_1()
                .justify_center()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(ancestor) =
                        ancestor.as_deref().filter(|_| !marked)
                    {
                        this.unmark(ancestor, cx);
                    } else {
                        this.toggle_mark(&crumbs.clone(), cx);
                    }
                    window.focus(&this.focus, cx);
                }));
            let filled = !marked && covered_by.is_none();
            actions = actions.child(if filled {
                let on = palette::on_highlight(theme);
                mark.bg(highlight)
                    .border_color(highlight)
                    .text_color(on)
                    .font_weight(FontWeight::SEMIBOLD)
                    .hover(move |style| {
                        style
                            .bg(highlight.opacity(0.85))
                            .border_color(highlight)
                    })
            } else {
                mark
            });
        }
    }
    let has_reveal = app.remote.is_none() && path.is_some();
    if app.remote.is_none()
        && let Some(reveal_path) = path
    {
        let tip = crate::i18n::explore::reveal_tooltip(locale);
        actions = actions.child(
            div()
                .flex_shrink_0()
                .debug_selector(|| "selection-reveal".into())
                .child(with_tooltip(
                    gpui_omarchy::icon_button(
                        "selection-reveal",
                        IconName::ExternalLink,
                        tip,
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .tab_stop(false)
                    .on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.reveal_path(&reveal_path, cx);
                            window.focus(&this.focus, cx);
                        },
                    )),
                    tip,
                )),
        );
    }

    let has_actions = !is_current_root || has_reveal;
    section
        .child(identity)
        .child(measure)
        .child(grid)
        .children(badges)
        .when(has_actions, |this| this.child(actions))
}

/// The biggest things that could plausibly go, with their total.
fn worth_section(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let total: u64 = app.insights.iter().map(|candidate| candidate.bytes).sum();
    let largest = app.insights.first().map_or(1, |candidate| candidate.bytes);
    let highlight = palette::highlight(theme);
    let mut section = div().flex().flex_col().gap(space::XS).child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pb(space::XS)
            .child(widgets::eyebrow(
                crate::i18n::explore::panel::worth_eyebrow(locale),
                cx,
            ))
            .when(total > 0, |this| {
                this.child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(highlight)
                        .child(human_bytes(total)),
                )
            }),
    );
    if app.insights.is_empty() {
        return section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(if app.tree().is_some() {
                    crate::i18n::explore::panel::worth_empty_done(locale)
                } else {
                    crate::i18n::explore::panel::worth_empty_waiting(locale)
                }),
        );
    }
    let selected = app.action_target();
    for (index, candidate) in app.insights.iter().enumerate() {
        let Some(node) = app.node_at(&candidate.crumbs) else {
            continue;
        };
        let (title, detail) = insight_text(app, candidate);
        let accent = palette::category_accent(theme, node.category);
        let active = selected.as_deref() == Some(candidate.crumbs.as_slice());
        let crumbs = candidate.crumbs.clone();
        section = section.child(
            div()
                .id(ElementId::Name(format!("insight-{index}").into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .px(space::SM)
                .py(space::XS)
                .when(active, |this| this.bg(theme.hover_fill()))
                .hover(|style| style.bg(theme.hover_fill()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.reveal(crumbs.clone(), cx);
                    window.focus(&this.focus, cx);
                }))
                .child(div().flex_shrink_0().w(px(2.)).h(space::XL).bg(accent))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.bright)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(text::CAPTION)
                                .text_color(theme.secondary.opacity(0.8))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(space::XS)
                        .flex_shrink_0()
                        .w(size::ROW_BAR)
                        .child(
                            div()
                                .text_size(text::BODY)
                                .text_color(theme.bright)
                                .child(human_bytes(candidate.bytes)),
                        )
                        .child(widgets::bar(
                            candidate.bytes as f32 / largest.max(1) as f32,
                            accent,
                            cx,
                        )),
                ),
        );
    }
    section
}

/// A finding's title, as the last two parts of its path, and why it is on
/// the list.
fn insight_text(app: &Ruum, candidate: &Candidate) -> (String, String) {
    let locale = app.locale;
    let tree = app.tree();
    let chain = tree
        .map_or_else(Vec::new, |tree| tree.resolve_chain(&candidate.crumbs));
    let names: Vec<&str> =
        chain.iter().skip(1).map(|node| &*node.name).collect();
    let tail = names
        .get(names.len().saturating_sub(2)..)
        .unwrap_or_default()
        .join("/");
    match &candidate.finding {
        Finding::Reclaimable(reason) => {
            (tail, reason.label_in(locale).to_string())
        }
        Finding::Worktrees { count, oldest_days } => (
            tail,
            crate::i18n::explore::panel::insight_worktrees(
                *count,
                u64::try_from(*oldest_days).unwrap_or(0),
                locale,
            ),
        ),
        Finding::StaleExperiments { count } => (
            crate::i18n::explore::panel::insight_stale_title(
                &tail,
                u64::try_from(STALE_DAYS).unwrap_or(0),
                locale,
            ),
            crate::i18n::explore::panel::insight_stale_detail(*count, locale),
        ),
    }
}

/// What is queued for removal, each with a way off the list.
fn marked_section(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let plan = app.plan();
    let count = app.marks.len();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(widgets::eyebrow(
            crate::i18n::explore::panel::marked_header(count, locale),
            cx,
        ))
        .when(count > 0, |this| {
            this.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(human_bytes(plan.bytes())),
            )
        });
    let mut section = div().flex().flex_col().gap(space::XS).child(header);
    if count == 0 {
        return section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::marked_empty(locale)),
        );
    }
    for (index, item) in app.marks.items().iter().take(MARKED_ROWS).enumerate()
    {
        let category = app
            .crumbs_for_path(&item.path)
            .and_then(|crumbs| app.node_at(&crumbs))
            .map_or(Category::Other, |node| node.category);
        let path = item.path.clone();
        section = section.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .text_size(text::CAPTION)
                .child(
                    div()
                        .flex_shrink_0()
                        .size(space::SM)
                        .rounded_full()
                        .bg(palette::category_accent(theme, category)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.foreground)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(crate::marks::display_path(
                            &item.path,
                            app.home.as_deref(),
                        )),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.secondary)
                        .child(human_bytes(item.bytes)),
                )
                .child(
                    div()
                        .id(ElementId::Name(format!("unmark-{index}").into()))
                        .flex_shrink_0()
                        .px(space::XS)
                        .text_color(theme.secondary.opacity(0.7))
                        .hover(|style| style.text_color(theme.danger))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.unmark(&path, cx);
                            window.focus(&this.focus, cx);
                        }))
                        .child("\u{00d7}"),
                ),
        );
    }
    if count > MARKED_ROWS {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::marked_more_on_review(
                    count - MARKED_ROWS,
                    locale,
                )),
        );
    }
    if !plan.covered.is_empty() || !plan.blocked.is_empty() {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::marked_nested_blocked(
                    plan.covered.len(),
                    plan.blocked.len(),
                    locale,
                )),
        );
    }
    section
}

/// Marked rows the panel lists before pointing at the review screen.
const MARKED_ROWS: usize = 6;

/// Floating toast notification rendered above the active screen.
fn toast_overlay(app: &Ruum, cx: &Context<'_, Ruum>) -> Option<Stateful<Div>> {
    let (message, status) = app.notice.as_ref()?;
    let theme = cx.omarchy().clone();
    let color = widgets::alert_color(*status, cx);
    let badge_icon = match status {
        Status::Success => IconName::CircleCheck,
        Status::Warning => IconName::TriangleAlert,
        Status::Error => IconName::CircleX,
        Status::Neutral => IconName::Info,
    };
    Some(
        div()
            .id("toast-notification")
            .debug_selector(|| "toast-notification".into())
            .occlude()
            .absolute()
            .bottom(size::TOAST_BOTTOM)
            .right(space::MD)
            .max_w(size::TOAST)
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::SM)
            .px(space::MD)
            .py(space::SM)
            .rounded(space::XS)
            .bg(theme.surface)
            .border_1()
            .border_color(color.opacity(0.6))
            .shadow_lg()
            .child(
                gpui_omarchy::icon(badge_icon)
                    .size(icon::MD)
                    .flex_shrink_0()
                    .text_color(color),
            )
            .child(
                div()
                    .debug_selector(|| "toast-message".into())
                    .flex_1()
                    .min_w_0()
                    .max_h(size::TOAST_MAX_H)
                    .overflow_hidden()
                    .text_size(text::BODY)
                    .text_color(theme.bright)
                    .child(message.clone()),
            )
            .child(
                div()
                    .id("toast-close")
                    .debug_selector(|| "toast-close".into())
                    .flex_shrink_0()
                    .cursor_pointer()
                    .p(space::XXS)
                    .rounded(space::XXS)
                    .hover(|s| s.bg(theme.normal_fill()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dismiss_toast(cx);
                    }))
                    .child(
                        gpui_omarchy::icon(IconName::Close)
                            .size(icon::SM)
                            .text_color(theme.secondary),
                    ),
            ),
    )
}

/// First-seen-per-version non-blocking update notification banner (Layer 1).
fn update_banner_overlay(
    app: &Ruum,
    cx: &Context<'_, Ruum>,
) -> Option<Stateful<Div>> {
    if app.update_modal_open
        || app.ai_setup_choice_modal.is_some()
        || app.billing_modal.is_some()
        || matches!(app.screen, Screen::Review | Screen::Running)
        || app.confirm_open
        || app.volumes_open
        || app.remote_docker_modal_open
        || app.remote_connect_confirm.is_some()
        || app.generated_script_dialog.is_some()
    {
        return None;
    }
    if !app.update_state.should_show_banner(
        &app.update_settings,
        app.update_banner_dismissed_version.as_deref(),
    ) {
        return None;
    }
    let info = app.update_state.info()?;
    let locale = app.locale;
    let theme = cx.omarchy().clone();
    let label = match &app.update_state {
        UpdateUiState::ReadyToInstall { .. } => {
            crate::i18n::pages::update_banner_ready(
                &info.latest_version,
                locale,
            )
        }
        _ => crate::i18n::pages::update_banner_available(
            &info.latest_version,
            locale,
        ),
    };
    let bottom_offset = if app.notice.is_some() {
        size::UPDATE_BANNER_STACKED_BOTTOM
    } else {
        size::TOAST_BOTTOM
    };

    Some(
        div()
            .id("update-banner")
            .debug_selector(|| "update-banner".into())
            .occlude()
            .absolute()
            .bottom(bottom_offset)
            .right(space::MD)
            .max_w(size::TOAST)
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(space::SM)
            .px(space::MD)
            .py(space::SM)
            .rounded(space::XS)
            .bg(theme.surface)
            .border_1()
            .border_color(theme.accent.opacity(0.6))
            .shadow_lg()
            .child(
                gpui_omarchy::icon(IconName::Download)
                    .size(icon::MD)
                    .flex_shrink_0()
                    .text_color(theme.accent),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_size(text::BODY)
                    .text_color(theme.bright)
                    .child(label),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .debug_selector(|| "update-banner-view".into())
                    .child(
                        button(
                            "update-banner-view",
                            crate::i18n::pages::update_banner_view(locale),
                            ButtonVariant::Primary,
                            cx,
                        )
                        .on_click(cx.listener(
                            |this, _, _, cx| {
                                this.dismiss_update_banner(cx);
                                this.open_update_modal(cx);
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .id("update-banner-close")
                    .debug_selector(|| "update-banner-close".into())
                    .flex_shrink_0()
                    .cursor_pointer()
                    .p(space::XXS)
                    .rounded(space::XXS)
                    .hover(|s| s.bg(theme.normal_fill()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dismiss_update_banner(cx);
                    }))
                    .child(
                        gpui_omarchy::icon(IconName::Close)
                            .size(icon::SM)
                            .text_color(theme.secondary),
                    ),
            ),
    )
}

/// Why folders were unreadable on macOS, and the one place to fix it.
///
/// Only once the scan has hit something it could not read and the process is
/// known to lack Full Disk Access: an unreadable folder has other causes, and
/// the hint must not nag when it would not help. A grant needs a relaunch, and
/// started from a terminal it is the terminal that needs it.
fn privacy_line(
    app: &Ruum,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Option<Div> {
    if app.progress.errors == 0 || app.full_disk_access != Some(false) {
        return None;
    }
    let locale = app.locale;
    let color = theme.warning;
    let errors = app.progress.errors;
    Some(
        div()
            .flex()
            .flex_col()
            .gap(space::SM)
            .px(space::SM)
            .py(space::SM)
            .border_1()
            .border_color(color.opacity(0.5))
            .text_size(text::CAPTION)
            .child(div().text_color(color).child(
                crate::i18n::explore::panel::privacy_message(errors, locale),
            ))
            .child(
                button(
                    "privacy",
                    crate::i18n::explore::panel::privacy_button(locale),
                    ButtonVariant::Outline,
                    cx,
                )
                .tab_stop(false)
                .justify_center()
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        cx.open_url(
                            ruum_core::access::FULL_DISK_ACCESS_SETTINGS,
                        );
                        window.focus(&this.focus, cx);
                    },
                )),
            ),
    )
}

/// The faster, fuller scan an administrator gets on Windows, and the way to
/// it. Only where it would help: on a whole NTFS drive walked without `-l`,
/// which is then read from its file table instead, or once the walk was
/// refused something. Hidden once asked, and while a removal runs, which a
/// restart would cut short.
fn administrator_line(
    app: &Ruum,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Option<Div> {
    if app.remote.is_some()
        || app.administrator != Some(false)
        || app.restarting
        || app.run.is_some()
    {
        return None;
    }
    let locale = app.locale;
    let errors = app.progress.errors;
    let message = if errors > 0 {
        // With `-l` the elevated copy walks too: only the reading is gained.
        crate::i18n::explore::panel::admin_unreadable(
            errors,
            app.options.follow_links,
            locale,
        )
    } else if app.file_table && !app.options.follow_links {
        crate::i18n::explore::panel::admin_file_table(locale).to_owned()
    } else {
        return None;
    };
    // Marks live only in this process; the new one starts without them.
    let message = if app.marks.is_empty() {
        message
    } else {
        crate::i18n::explore::panel::admin_marks_warning(&message, locale)
    };
    let color = theme.warning;
    Some(
        div()
            .flex()
            .flex_col()
            .gap(space::SM)
            .px(space::SM)
            .py(space::SM)
            .border_1()
            .border_color(color.opacity(0.5))
            .text_size(text::CAPTION)
            .child(div().text_color(color).child(message))
            .child(
                button(
                    "administrator",
                    crate::i18n::explore::panel::admin_button(locale),
                    ButtonVariant::Outline,
                    cx,
                )
                .tab_stop(false)
                .justify_center()
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.restart_as_administrator(cx);
                    },
                )),
            ),
    )
}

/// Free space on the volume now, and after the marks go.
fn disk_section(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let device = app.device.clone().unwrap_or_default();
    // The disk header doubles as the way to another volume: it opens the
    // picker, like `V` does. A plain label would hide that the scan can move.
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .child(widgets::eyebrow(
            crate::i18n::explore::panel::disk_eyebrow(locale),
            cx,
        ))
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary.opacity(0.6))
                .child(device),
        )
        .child(div().flex_1())
        .child(
            button(
                "volumes",
                crate::i18n::explore::panel::source_button(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .tab_stop(false)
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_volumes(cx);
                this.apply_focus(window, cx);
            })),
        );
    let mut section = div().flex().flex_col().gap(space::SM).child(header);
    let plan = app.plan();
    let reclaiming = plan.reclaim();
    let Some(space_info) = app.space else {
        return section
            .child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(
                        crate::i18n::explore::panel::free_space_unavailable(
                            locale,
                        ),
                    ),
            )
            .children(
                (!app.marks.is_empty())
                    .then(|| review_button(app, reclaiming, theme, cx)),
            );
    };
    // The meter measures this volume, so it projects only the marks whose
    // bytes come back to it; the rest is said, never added.
    let after = space_info.after_removing(reclaiming);
    let highlight = palette::highlight(theme);
    let (number, unit) =
        widgets::split_size(&human_bytes(space_info.available));
    let total = space_info.total.max(1) as f32;
    let used_now = (space_info.used() as f32 / total).clamp(0.0, 1.0);
    let used_after = (after.used() as f32 / total).clamp(0.0, used_now);

    section = section.child(
        div()
            .flex()
            .flex_row()
            .items_end()
            .child(widgets::measure(
                number,
                text::FIGURE,
                crate::i18n::explore::panel::unit_free(&unit, locale),
                text::BODY,
                cx,
            ))
            .child(div().flex_1())
            .when(reclaiming > 0, |this| {
                // Lifted like the unit beside the figure, onto its baseline.
                this.child(
                    div()
                        .text_size(text::TITLE)
                        .line_height(text::TITLE)
                        .pb(gpui_kit::Rems(
                            (text::FIGURE.0 - text::TITLE.0) * 0.2,
                        ))
                        .text_color(highlight)
                        .child(crate::i18n::explore::panel::arrow_free(
                            &human_bytes(after.available),
                            locale,
                        )),
                )
            }),
    );
    // Used space from the left; the slice the marks give back is the hatched
    // end of it, so the gap it leaves is exactly what comes back.
    section = section.child(
        div()
            .relative()
            .w_full()
            .h(space::SM)
            .bg(theme.foreground.opacity(0.08))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h_full()
                    .w(relative(used_after))
                    .bg(theme.foreground.opacity(0.28)),
            )
            .child(
                div()
                    .absolute()
                    .left(relative(used_after))
                    .top_0()
                    .h_full()
                    .w(relative(used_now - used_after))
                    .bg(highlight.opacity(0.25))
                    .child(
                        div()
                            .size_full()
                            .bg(pattern_slash(highlight, 1.0, 3.0)),
                    ),
            ),
    );
    if let Some(left_out) = not_counted(&plan, locale) {
        section = section.child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::not_counted_here(
                    &left_out, locale,
                )),
        );
    }
    section
        .child(
            div()
                .flex()
                .flex_row()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::panel::used_amount(
                    &human_bytes(space_info.used()),
                    locale,
                ))
                .child(div().flex_1())
                .child(crate::i18n::explore::panel::total_amount(
                    &human_bytes(space_info.total),
                    locale,
                )),
        )
        .children(
            (!app.marks.is_empty())
                .then(|| review_button(app, reclaiming, theme, cx)),
        )
}

/// What the volume meter leaves out, and why, when it leaves anything out:
/// bytes marked on another volume come back there, and bytes no volume can
/// be found for are not claimed at all. `None` when every marked byte is
/// this volume's, which is the usual case.
fn not_counted(plan: &Plan, locale: crate::i18n::Locale) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if plan.foreign() > 0 {
        parts.push(crate::i18n::explore::panel::other_volumes(
            &human_bytes(plan.foreign()),
            locale,
        ));
    }
    if plan.unattributed() > 0 {
        parts.push(crate::i18n::explore::panel::unattributed_bytes(
            &human_bytes(plan.unattributed()),
            locale,
        ));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The way to the review screen, where the saving is: it says what is
/// marked and what it frees, so the number that matters is the thing to
/// press. Outlined in the highlight, so it does not compete with the filled
/// "Mark for removal" above it.
fn review_button(
    app: &Ruum,
    reclaiming: u64,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> impl IntoElement {
    let highlight = palette::highlight(theme);
    let count = app.marks.len();
    div()
        .id("review")
        .debug_selector(|| "review".into())
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .mt(space::XS)
        .px(space::MD)
        .py(space::SM)
        .border_1()
        .border_color(highlight)
        .bg(highlight.opacity(0.1))
        .hover(move |style| style.bg(highlight.opacity(0.18)))
        .active(move |style| style.bg(highlight.opacity(0.26)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_review();
            cx.notify();
            window.focus(&this.focus, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(text::BODY)
                .text_color(highlight)
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(crate::i18n::explore::panel::review_marked_button(
                    count,
                    &human_bytes(reclaiming),
                    app.locale,
                )),
        )
        .child(gpui_omarchy::keycap("c", cx))
}

// ── key bar ─────────────────────────────────────────────────────────────

/// The keys, quietly: outlines and light labels, there when needed. Every
/// hint is also clickable so mouse users can trigger the same Explore actions.
fn key_bar(
    app: &Ruum,
    theme: &Theme,
    window: &Window,
    cx: &Context<'_, Ruum>,
) -> Div {
    type HintClickFn = fn(&mut Ruum, &mut Window, &mut Context<'_, Ruum>);
    type HintHandler = (&'static str, HintClickFn);

    let locale = app.locale;
    let find_focused = app.is_find_focused(window, cx);
    // Most useful first, so a narrow window clips the least useful.
    let hints = crate::i18n::explore::key_hints(locale);
    let hint_btn = |id: &'static str,
                    keys: &'static str,
                    label: &'static str,
                    on_click: HintClickFn| {
        div()
            .id(id)
            .debug_selector(move || id.into())
            .flex_shrink_0()
            .cursor_pointer()
            .px(space::XS)
            .py(space::XXS)
            .hover(|s| s.bg(theme.hover_fill()))
            .active(|s| s.bg(theme.pressed_fill()))
            .child(widgets::hint(keys, label, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
                this.apply_focus(window, cx);
                if !this.is_editing(window, cx) {
                    window.focus(&this.focus, cx);
                }
            }))
    };
    let handlers: [HintHandler; 11] = [
        ("keybar-mark", |this, _, cx| {
            this.toggle_mark_selected(cx);
        }),
        ("keybar-open", |this, _, cx| {
            this.descend(cx);
        }),
        ("keybar-up", |this, _, cx| {
            this.ascend(cx);
        }),
        ("keybar-review", |this, _, cx| {
            this.open_review_or_notice(cx);
        }),
        ("keybar-move", |this, _, cx| {
            this.cycle_sibling(1, cx);
        }),
        ("keybar-filter", |this, window, cx| {
            if this.find_open && this.find.is_empty() {
                this.clear_find_input(window, cx);
            } else {
                this.open_find_input(window, cx);
            }
        }),
        ("keybar-depth", |this, _, cx| {
            if this.layout_options.max_depth >= 6 {
                this.adjust_depth(-5, cx);
            } else {
                this.adjust_depth(1, cx);
            }
        }),
        ("keybar-mode", |this, _, cx| {
            this.set_mode((this.mode_index() + 1) % 3, cx);
        }),
        ("keybar-reset", |this, _, cx| {
            this.reset_view(cx);
        }),
        ("keybar-volumes", |this, _, cx| {
            this.open_volumes(cx);
        }),
        ("keybar-rescan", |this, _, cx| {
            this.start_scan(cx);
        }),
    ];

    let mut lane = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::SM)
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .when(find_focused, |this| this.opacity(0.45));
    for ((keys, label), (id, handler)) in hints.into_iter().zip(handlers) {
        lane = lane.child(hint_btn(id, keys, label, handler));
    }

    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .px(space::LG)
        .py(space::XS)
        .border_t_1()
        .border_color(theme.divider())
        .child(lane);
    if (app.view.scale - 1.0).abs() > 0.01 {
        row = row.child(with_tooltip(
            div()
                .id("keybar-zoom-reset")
                .debug_selector(|| "keybar-zoom-reset".into())
                .flex_shrink_0()
                .cursor_pointer()
                .px(space::XS)
                .py(space::XXS)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .hover(|s| s.bg(theme.hover_fill()).text_color(theme.bright))
                .child(format!("{:.1}\u{00d7}", app.view.scale))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.reset_view(cx);
                    window.focus(&this.focus, cx);
                })),
            crate::i18n::explore::reset_zoom_tooltip(locale),
        ));
    }
    let scan = if app.is_indexing() {
        crate::i18n::explore::scan_status_scanning(
            app.progress.files,
            &human_bytes(app.progress.bytes),
            locale,
        )
    } else if app.progress.cancelled {
        crate::i18n::explore::scan_status_cancelled(app.progress.files, locale)
    } else {
        crate::i18n::explore::scan_status_done(
            app.progress.files,
            app.scan_elapsed.map(|time| time.as_secs_f32()),
            locale,
        )
    };
    row.child(hint_btn(
        "keybar-help",
        "?",
        crate::i18n::explore::all_keys_hint(locale),
        |this, _, cx| {
            this.show_help = !this.show_help;
            cx.notify();
        },
    ))
    .child(
        div()
            .flex_shrink_0()
            .text_size(text::CAPTION)
            .text_color(theme.secondary.opacity(0.7))
            .child(scan),
    )
}

/// What the viewport shows while the first scan is running.
fn scanning_panel(app: &Ruum, theme: &Theme, cx: &Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    if let Some(error) = &app.scan_error {
        return div()
            .debug_selector(|| "scan-error".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(space::LG)
            .bg(theme.inset)
            .child(
                gpui_omarchy::icon(gpui_omarchy::IconName::X)
                    .size(icon::LG)
                    .text_color(theme.danger),
            )
            .child(
                div()
                    .text_size(text::TITLE)
                    .text_color(theme.bright)
                    .child(crate::i18n::explore::scanning::scan_failed(locale)),
            )
            .child(
                div()
                    .max_w(size::HELP)
                    .p(space::MD)
                    .border_1()
                    .border_color(theme.danger)
                    .text_color(theme.danger)
                    .text_size(text::BODY)
                    .child(error.clone()),
            )
            .children(app.remote_progress.directory.as_ref().map(|path| {
                div()
                    .max_w(size::HELP)
                    .truncate()
                    .text_size(text::CAPTION)
                    .text_color(theme.secondary)
                    .child(crate::i18n::explore::scanning::last_directory(
                        &path.display().to_string(),
                        locale,
                    ))
            }))
            .child(
                div().debug_selector(|| "scan-retry".into()).child(
                    button(
                        "scan-retry",
                        crate::i18n::explore::scanning::retry_scan(locale),
                        ButtonVariant::Outline,
                        cx,
                    )
                    .tab_stop(false)
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.start_scan(cx);
                            window.focus(&this.focus, cx);
                        },
                    )),
                ),
            );
    }
    let progress = &app.progress;
    let cancelled = !app.is_scanning_any() && progress.cancelled;
    let recent_dir = if app.remote.is_some() {
        app.remote_progress.directory.as_ref()
    } else {
        app.scan_preview
            .as_ref()
            .and_then(|preview| preview.directory.as_ref())
    };
    let root_disp = widgets::display_root(app);
    div()
        .debug_selector(|| "scan-reading".into())
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap(space::LG)
        .bg(theme.inset)
        .when(!cancelled, |panel| {
            panel.child(
                gpui_omarchy::icon(gpui_omarchy::IconName::Loader)
                    .size(icon::LG)
                    .text_color(theme.accent),
            )
        })
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.bright)
                .child(if cancelled {
                    crate::i18n::explore::scanning::stopped_reading(
                        &root_disp, locale,
                    )
                } else {
                    crate::i18n::explore::scanning::reading_root(
                        &root_disp, locale,
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::XL)
                .child(widgets::stat(
                    crate::i18n::explore::scanning::stat_files(locale),
                    widgets::human_count(progress.files),
                    cx,
                ))
                .child(widgets::stat(
                    crate::i18n::explore::scanning::stat_directories(locale),
                    widgets::human_count(progress.dirs),
                    cx,
                ))
                .child(widgets::stat(
                    crate::i18n::explore::scanning::stat_measured(locale),
                    human_bytes(progress.bytes),
                    cx,
                ))
                .child(widgets::stat_colored(
                    crate::i18n::explore::scanning::stat_unreadable(locale),
                    widgets::human_count(progress.errors),
                    if progress.errors > 0 {
                        theme.warning
                    } else {
                        theme.secondary
                    },
                    cx,
                )),
        )
        .when(!cancelled, |panel| {
            panel.child(
                div()
                    .debug_selector(|| "scan-meter".into())
                    .w(size::SCANNING_METER)
                    .child(widgets::meter_row(
                        "",
                        "",
                        progress_estimate(progress.files),
                        theme.accent,
                        cx,
                    )),
            )
        })
        .children(recent_dir.map(|path| {
            div()
                .debug_selector(|| "scan-directory".into())
                .max_w(size::HELP)
                .min_w_0()
                .truncate()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::scanning::recent_directory(
                    &path.display().to_string(),
                    locale,
                ))
        }))
        .child(
            div()
                .text_size(text::BODY)
                .text_color(theme.secondary)
                .child(if cancelled {
                    crate::i18n::explore::scanning::scan_cancelled_note(locale)
                } else {
                    crate::i18n::explore::scanning::scan_running_note(locale)
                }),
        )
        // A failed scan has nothing left to cancel either.
        .child(if app.is_scanning_any() {
            button(
                "cancel-scan",
                crate::i18n::explore::scanning::cancel(locale),
                ButtonVariant::Outline,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.cancel_scan(cx);
                window.focus(&this.focus, cx);
            }))
        } else {
            button(
                "scan-again",
                crate::i18n::explore::scanning::scan_again(locale),
                ButtonVariant::Outline,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.start_scan(cx);
                window.focus(&this.focus, cx);
            }))
        })
}

/// A scan has no total to measure against, so the meter shows the work done
/// rather than pretending to know how far along it is.
fn progress_estimate(files: u64) -> f32 {
    if files == 0 {
        0.06
    } else {
        // Asymptotic: the bar keeps moving while the walk continues.
        let scaled = files as f32 / (files as f32 + 20_000.0);
        (0.1 + scaled * 0.85).min(0.99)
    }
}

fn inline_filter(
    app: &Ruum,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<'_, Ruum>,
) -> Div {
    let locale = app.locale;
    let tip = crate::i18n::explore::filter_tooltip(locale);
    if !app.find_open && app.find.is_empty() {
        return div()
            .flex_shrink_0()
            .debug_selector(|| "trail-filter".into())
            .child(with_tooltip(
                gpui_omarchy::icon_button(
                    "trail-filter",
                    IconName::Search,
                    tip,
                    ButtonVariant::Secondary,
                    cx,
                )
                .tab_stop(false)
                .on_click(cx.listener(
                    |this, _, window, cx| {
                        this.open_find_input(window, cx);
                    },
                )),
                tip,
            ));
    }

    let Some(input_state) = app.find_input.clone() else {
        return div();
    };
    let is_focused = input_state.read(cx).focus_handle(cx).is_focused(window);
    let mut editor_style = theme.input_style();
    editor_style.foreground = theme.bright;
    editor_style.muted_foreground = theme.secondary.opacity(0.7);
    editor_style.background = if is_focused {
        theme.hover_fill()
    } else {
        theme.normal_fill()
    };
    editor_style.selection = theme.accent.opacity(0.32);
    editor_style.caret = theme.accent;
    input_state.update(cx, |state, _| state.set_editor_style(editor_style));

    // Compact Zed/VSCode-style match counter inside the bar; full count, byte
    // total, and key hints surface in tooltips so the input width stays steady.
    let badge: Option<(String, String, bool)> = match app.matches.as_deref() {
        _ if !app.find.trim().is_empty()
            && app.finding
            && app.matches.is_none() =>
        {
            Some((
                "\u{2026}".to_owned(),
                crate::i18n::explore::scanning::find_searching(locale)
                    .to_owned(),
                false,
            ))
        }
        None => None,
        Some(matches) if matches.count == 0 => Some((
            "0".to_owned(),
            crate::i18n::explore::scanning::find_no_matches(locale).to_owned(),
            true,
        )),
        Some(matches) => Some((
            human_count(matches.count as u64),
            format!(
                "{} \u{00b7} {}",
                crate::i18n::explore::scanning::find_matches(
                    matches.count,
                    &human_bytes(matches.bytes),
                    locale,
                ),
                if app.filter_applied {
                    crate::i18n::explore::scanning::find_esc_clears(locale)
                } else {
                    crate::i18n::explore::scanning::find_enter_shows_only(
                        locale,
                    )
                },
            ),
            false,
        )),
    };
    let can_apply = !app.find.is_empty() && !app.filter_applied;
    let highlight = palette::highlight(theme);
    let icon_tip = if app.find.is_empty() {
        crate::i18n::explore::scanning::find_type_to_filter(locale)
    } else {
        tip
    };

    let search_icon = with_tooltip(
        div()
            .id("trail-filter")
            .debug_selector(|| "trail-filter".into())
            .flex_shrink_0()
            .cursor_pointer()
            .p(space::XXS)
            .hover(|s| s.bg(theme.hover_fill()))
            .active(|s| s.bg(theme.pressed_fill()))
            .child(
                gpui_omarchy::icon(IconName::Search)
                    .size(icon::SM)
                    .text_color(if is_focused {
                        theme.accent
                    } else if app.filter_applied {
                        highlight
                    } else {
                        theme.secondary
                    }),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                if this.find.is_empty() {
                    this.clear_find_input(window, cx);
                } else if this.is_editing(window, cx) {
                    window.focus(&this.focus, cx);
                } else {
                    this.open_find_input(window, cx);
                }
            })),
        icon_tip,
    );

    // No outer `overflow_hidden()` or tooltip wrapper over the editor so the
    // 1.5/2 px caret at offset 0 is never clipped and pointer hits land directly
    // inside `InputState`.
    let query_lane = div()
        .id("inline-filter-input")
        .flex()
        .items_center()
        .flex_1()
        .min_w(Rems(5.0))
        .px(space::XXS)
        .cursor_text()
        .child(gpui_kit::base::Input::new(&input_state));

    let clear_tip = if app.filter_applied {
        crate::i18n::explore::scanning::find_esc_clears(locale)
    } else {
        crate::i18n::explore::find_clear_tooltip(locale)
    };
    let clear_btn = with_tooltip(
        div()
            .id("find-clear")
            .debug_selector(|| "find-clear".into())
            .flex_shrink_0()
            .cursor_pointer()
            .p(space::XXS)
            .hover(|s| s.bg(theme.hover_fill()))
            .active(|s| s.bg(theme.pressed_fill()))
            .child(
                gpui_omarchy::icon(IconName::Close)
                    .size(icon::SM)
                    .text_color(theme.secondary),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_find_input(window, cx);
            })),
        clear_tip,
    );

    let focus_target = input_state;
    div()
        .debug_selector(|| "inline-filter".into())
        .flex()
        .flex_row()
        .items_center()
        .gap(space::XS)
        .px(space::XS)
        .py(space::XS)
        .w(size::INLINE_FIND)
        .min_w(size::INLINE_FIND_MIN)
        .flex_shrink(1.0)
        .overflow_hidden()
        .border_1()
        .border_color(if is_focused {
            theme.accent
        } else if app.filter_applied {
            highlight
        } else {
            theme.control_border()
        })
        .bg(if is_focused {
            theme.hover_fill()
        } else {
            theme.normal_fill()
        })
        .text_size(text::BODY)
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            let handle = focus_target.read(cx).focus_handle(cx);
            if !handle.is_focused(window) {
                window.focus(&handle, cx);
            }
        })
        .child(search_icon)
        .child(query_lane)
        .when_some(badge, |this, (label, badge_tip, is_empty_matches)| {
            this.child(with_tooltip(
                div()
                    .id("inline-filter-count")
                    .flex_shrink_0()
                    .px(space::XXS)
                    .text_size(text::CAPTION)
                    .text_color(if is_empty_matches {
                        theme.danger
                    } else if app.filter_applied {
                        highlight
                    } else {
                        theme.secondary
                    })
                    .whitespace_nowrap()
                    .child(label),
                badge_tip,
            ))
        })
        .when(can_apply, |this| {
            let apply_tip = format!(
                "{} \u{00b7} {}",
                crate::i18n::explore::find_apply_button(locale),
                crate::i18n::explore::scanning::find_enter_shows_only(locale),
            );
            this.child(with_tooltip(
                div()
                    .id("find-apply")
                    .debug_selector(|| "find-apply".into())
                    .flex_shrink_0()
                    .cursor_pointer()
                    .p(space::XXS)
                    .hover(|s| s.bg(theme.hover_fill()))
                    .active(|s| s.bg(theme.pressed_fill()))
                    .child(
                        gpui_omarchy::icon(IconName::Check)
                            .size(icon::SM)
                            .text_color(theme.accent),
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.apply_filter(cx);
                        window.focus(&this.focus, cx);
                    })),
                apply_tip,
            ))
        })
        .child(clear_btn)
}

fn short_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The marked ancestor of a path, if any, so the UI can explain nesting.
fn marks_ancestor(
    app: &Ruum,
    path: Option<&std::path::Path>,
) -> Option<String> {
    let path = path?;
    app.marks
        .items()
        .iter()
        .filter(|item| item.path != path && path.starts_with(&item.path))
        .map(|item| short_name(&item.path))
        .next()
}

// ── review ──────────────────────────────────────────────────────────────

fn review(app: &Ruum, window: &mut Window, cx: &mut Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let theme = cx.omarchy().clone();
    let plan = app.plan();
    let items: Vec<Target> = app.marks.items().to_vec();
    let covered: Vec<Target> = plan.covered.clone();
    let blocked = plan.blocked.clone();

    let mut list = div()
        .id("marked-list")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset);

    if items.is_empty() {
        list = list.child(
            div()
                .p(space::XXL)
                .text_color(theme.secondary)
                .child(crate::i18n::review::review_empty(locale)),
        );
    }

    for (index, item) in items.iter().take(LIST_LIMIT).enumerate() {
        let is_covered =
            covered.iter().any(|covered| covered.path == item.path);
        let blocked_reason = blocked
            .iter()
            .find(|blocked| blocked.path == item.path)
            .map(|blocked| blocked.reason.clone());
        list = list.child(mark_row(
            index,
            item,
            is_covered,
            blocked_reason,
            app,
            &theme,
            cx,
        ));
    }
    if items.len() > LIST_LIMIT {
        list = list.child(
            div()
                .px(space::MD)
                .py(space::SM)
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::review::review_list_truncated(
                    items.len() - LIST_LIMIT,
                    locale,
                )),
        );
    }

    let summary = review_summary(app, &plan, &theme, window, cx);
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header(
            crate::i18n::review::review_title(locale),
            &crate::i18n::review::review_subtitle(
                app.marks.len(),
                &human_bytes(plan.bytes()),
                locale,
            ),
            &theme,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::LG)
                .p(space::LG)
                .flex_1()
                .min_h_0()
                .child(list)
                .child(summary),
        )
        .child(review_footer(app, &theme, cx))
}

/// One marked path. Lanes are fixed, so names, bars and sizes line up down
/// the list and sizes can be compared by eye.
fn mark_row(
    index: usize,
    item: &Target,
    covered: bool,
    blocked: Option<String>,
    app: &Ruum,
    theme: &Theme,
    cx: &Context<'_, Ruum>,
) -> Div {
    let locale = app.locale;
    let root_value = app.tree().map_or(0, |tree| tree.bytes);
    let native_command = (!covered && blocked.is_none())
        .then(|| app.match_tool_cleaner(&item.path))
        .flatten()
        .map(|spec| spec.display_command());
    let path_text = crate::marks::display_path(&item.path, app.home.as_deref());
    let color = if blocked.is_some() || covered {
        theme.secondary
    } else {
        theme.foreground
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .px(space::MD)
        .py(space::SM)
        .border_b_1()
        .border_color(theme.divider())
        .child(
            gpui_omarchy::icon(if item.is_dir {
                gpui_omarchy::IconName::FolderOpen
            } else {
                gpui_omarchy::IconName::File
            })
            .size(icon::SM)
            .flex_shrink_0()
            .text_color(theme.secondary),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::XXS)
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .min_w_0()
                        .text_color(color)
                        .child(short_name(&item.path)),
                )
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(path_text),
                ),
        )
        .children(covered.then(|| {
            widgets::chip(
                crate::i18n::review::inside_marked_dir(locale),
                theme.secondary,
                cx,
            )
        }))
        .children(blocked.map(|reason| {
            widgets::chip(
                crate::i18n::review::blocked_reason(&reason, locale),
                theme.warning,
                cx,
            )
        }))
        .children(
            native_command.map(|cmd| widgets::chip(cmd, theme.accent, cx)),
        )
        .child(div().w(size::SHARE_LANE).flex_shrink_0().child(
            widgets::glyph_bar(
                item.bytes,
                root_value.max(1),
                8,
                theme.secondary,
                cx,
            ),
        ))
        .child(
            // Comparable numbers right-align.
            div()
                .w(size::SIZE_LANE)
                .flex_shrink_0()
                .flex()
                .justify_end()
                .text_color(theme.bright)
                .child(human_bytes(item.bytes)),
        )
        .child(
            button(
                ElementId::Name(SharedString::from(format!("unmark-{index}"))),
                crate::i18n::review::unmark(locale),
                ButtonVariant::Outline,
                cx,
            )
            .on_click(cx.listener({
                let path = item.path.clone();
                move |this, _, _, cx| this.unmark(&path.clone(), cx)
            })),
        )
}

fn review_summary(
    app: &Ruum,
    plan: &ruum_core::removal::Plan,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<'_, Ruum>,
) -> Div {
    let locale = app.locale;
    // What comes back to the volume on screen, which is all its meter can
    // project; the totals below say what the removal does in full.
    let reclaiming = plan.reclaim();
    // The part of the saving that lands elsewhere, said rather than added to
    // this volume's projection, so the two numbers cannot be confused.
    let left_out = not_counted(plan, locale).map(|left_out| {
        widgets::row(
            crate::i18n::review::not_counted_label(locale),
            left_out,
            cx,
        )
    });
    let trash = app.trash_backend.is_available();

    // One silhouette for one either-or choice, reversible option first.
    let entity = cx.entity().downgrade();
    let mode = button_group(
        "removal-mode",
        vec![
            ChoiceItem::new("trash", crate::i18n::review::mode_trash(locale))
                .disabled(!trash),
            ChoiceItem::new(
                "permanent",
                crate::i18n::review::mode_permanent(locale),
            ),
        ],
        Some(usize::from(app.removal_mode == RemovalMode::Permanent)),
        move |index, _, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.removal_mode = if index == 0 {
                    RemovalMode::Trash
                } else {
                    RemovalMode::Permanent
                };
                cx.notify();
            });
        },
        window,
        cx,
    );

    let explanation = if app.remote.is_some() {
        crate::i18n::review::explanation_remote(locale).to_string()
    } else {
        match app.removal_mode {
            RemovalMode::Trash => crate::i18n::review::explanation_trash(
                app.trash_backend.label_in(locale),
                locale,
            ),
            RemovalMode::Permanent => {
                crate::i18n::review::explanation_permanent(locale).to_string()
            }
        }
    };

    let (native_count, has_prune) = app.native_tool_stats(plan);
    let native_note = (native_count > 0 && app.remote.is_none()).then(|| {
        div()
            .text_size(text::CAPTION)
            .text_color(theme.accent)
            .child(crate::i18n::review::native_tool_summary_note(
                has_prune, locale,
            ))
    });

    let mut panel = div()
        .flex()
        .flex_col()
        .gap(space::XL)
        .w(size::REVIEW_SUMMARY)
        .flex_shrink_0()
        .p(space::LG)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section(
                    crate::i18n::review::section_what_happens(locale),
                    cx,
                ))
                .children(app.remote.is_none().then_some(mode))
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(explanation),
                )
                .children(native_note),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section(
                    crate::i18n::review::section_totals(locale),
                    cx,
                ))
                .child(widgets::row(
                    crate::i18n::review::row_marked(locale),
                    format!("{}", app.marks.len()),
                    cx,
                ))
                .child(widgets::row(
                    crate::i18n::review::row_acted_on(locale),
                    format!("{}", plan.targets.len()),
                    cx,
                ))
                .child(widgets::row(
                    crate::i18n::review::row_nested(locale),
                    format!("{}", plan.covered.len()),
                    cx,
                ))
                .child(widgets::row(
                    crate::i18n::review::row_kept_back(locale),
                    format!("{}", plan.blocked.len()),
                    cx,
                ))
                .child(widgets::row(
                    crate::i18n::review::row_space_freed(locale),
                    human_bytes(plan.bytes()),
                    cx,
                ))
                .children(left_out),
        );

    if let Some(volume) = app.space {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(space::SM)
                .child(widgets::section(
                    crate::i18n::review::section_volume(locale),
                    cx,
                ))
                .child(widgets::space_meter_in(volume, reclaiming, locale, cx)),
        );
    }

    if !plan.blocked.is_empty() {
        let mut blocked = div().flex().flex_col().gap(space::XS);
        for item in plan.blocked.iter().take(6) {
            blocked = blocked.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(theme.warning)
                    .child(format!(
                        "{}: {}",
                        short_name(&item.path),
                        crate::i18n::review::blocked_reason(
                            &item.reason,
                            locale
                        )
                    )),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(space::XS)
                .child(widgets::section(
                    crate::i18n::review::section_kept_back(locale),
                    cx,
                ))
                .child(blocked),
        );
    }

    panel
        .child(div().flex_1())
        .child(export_controls(plan, locale, cx))
        .child(commit_controls(app, plan, cx))
}

/// The list handed on instead of acted on: saved as paths, or copied as a
/// prompt for a coding agent to do the cleanup with care.
fn export_controls(
    plan: &ruum_core::removal::Plan,
    locale: crate::i18n::Locale,
    cx: &Context<'_, Ruum>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .justify_end()
        .gap(space::SM)
        .child(
            button(
                "save-list",
                crate::i18n::review::save_list(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_delete_list(cx);
            })),
        )
        .child(
            button(
                "copy-prompt",
                crate::i18n::review::copy_prompt(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.copy_agent_prompt(cx);
            })),
        )
        .child(
            button(
                "save-script",
                crate::i18n::review::save_script(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_delete_script(cx);
            })),
        )
        .child(
            button(
                "copy-script",
                crate::i18n::review::copy_script(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .disabled(plan.is_empty())
            .on_click(cx.listener(|this, _, _, cx| {
                this.copy_delete_script(cx);
            })),
        )
}

/// The screen's one commitment. Moving to the trash is the default commit,
/// so it is the primary action; a permanent deletion is destructive, so it is
/// the danger action and asks first, which its ellipsis promises.
fn commit_controls(
    app: &Ruum,
    plan: &ruum_core::removal::Plan,
    cx: &Context<'_, Ruum>,
) -> Div {
    let locale = app.locale;
    let count = plan.targets.len();
    let (label, variant) = if app.remote.is_some() {
        (
            crate::i18n::review::generate_remote_script_button(count, locale),
            ButtonVariant::Primary,
        )
    } else {
        match app.removal_mode {
            RemovalMode::Trash => (
                crate::i18n::review::move_to_trash_button(count, locale),
                ButtonVariant::Primary,
            ),
            RemovalMode::Permanent => (
                crate::i18n::review::delete_button(count, locale),
                ButtonVariant::Danger,
            ),
        }
    };
    let unavailable = count == 0
        || (app.remote.is_none()
            && app.removal_mode == RemovalMode::Trash
            && !app.trash_backend.is_available());

    let commit_btn = button("commit", label, variant, cx)
        .disabled(unavailable)
        .on_click(cx.listener(|this, _, window, cx| {
            this.commit(cx);
            this.apply_focus(window, cx);
        }));
    let commit_slot = if app.remote.is_some() {
        div()
            .debug_selector(|| "generate-remote-script".into())
            .child(commit_btn)
    } else {
        div().debug_selector(|| "commit".into()).child(commit_btn)
    };

    div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(space::SM)
        .child(
            button(
                "back",
                crate::i18n::review::back(locale),
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.screen = Screen::Explore;
                cx.notify();
                window.focus(&this.focus, cx);
            })),
        )
        .child(commit_slot)
}

fn review_footer(app: &Ruum, theme: &Theme, cx: &App) -> Div {
    let locale = app.locale;
    let commit = match app.removal_mode {
        RemovalMode::Trash => crate::i18n::review::commit_trash_hint(locale),
        RemovalMode::Permanent => {
            crate::i18n::review::commit_delete_hint(locale)
        }
    };
    let avail = app
        .space
        .map_or_else(|| "?".into(), |space| human_bytes(space.available));
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::SM)
        .border_t_1()
        .border_color(theme.divider())
        .children(
            app.remote
                .is_none()
                .then(|| widgets::hint("enter", commit, cx)),
        )
        .children(app.remote.is_none().then(|| {
            widgets::hint("m", crate::i18n::review::trash_hint(locale), cx)
        }))
        .children(app.remote.is_none().then(|| {
            widgets::hint("p", crate::i18n::review::permanent_hint(locale), cx)
        }))
        .child(widgets::hint(
            "e",
            crate::i18n::review::save_script_hint(locale),
            cx,
        ))
        .child(widgets::hint(
            "y",
            crate::i18n::review::copy_script_hint(locale),
            cx,
        ))
        .child(widgets::hint(
            "!",
            crate::i18n::review::unmark_all_hint(locale),
            cx,
        ))
        .child(widgets::hint(
            "s",
            crate::i18n::review::save_list_hint(locale),
            cx,
        ))
        .child(widgets::hint(
            "a",
            crate::i18n::review::copy_prompt_hint(locale),
            cx,
        ))
        .child(widgets::hint(
            "esc",
            crate::i18n::review::back_hint(locale),
            cx,
        ))
        .child(div().flex_1())
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::review::available_footer(&avail, locale)),
        )
}

// ── running ─────────────────────────────────────────────────────────────

fn running(app: &Ruum, cx: &gpui_kit::Context<'_, Ruum>) -> Div {
    let theme = cx.omarchy().clone();
    let summary = app.run_summary.clone();
    let done = summary.removed + summary.failed as u64;
    let progress = if summary.total == 0 {
        0.0
    } else {
        done as f32 / summary.total as f32
    };

    let mut log = div()
        .id("run-log")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset);
    for (path, outcome) in app.run_log.iter().rev().take(200) {
        let ok = outcome.is_ok();
        log = log.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .px(space::MD)
                .py(space::XS)
                .text_size(text::CAPTION)
                .child(
                    gpui_omarchy::icon(if ok {
                        gpui_omarchy::IconName::Check
                    } else {
                        gpui_omarchy::IconName::X
                    })
                    .size(icon::SM)
                    .text_color(if ok {
                        theme.success
                    } else {
                        theme.danger
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if ok {
                            theme.foreground
                        } else {
                            theme.danger
                        })
                        .child(run_log_display_name(path)),
                )
                .children(outcome.as_ref().err().map(|error| {
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.warning)
                        .child(error.clone())
                })),
        );
    }

    let locale = app.locale;
    let progress_subtitle =
        crate::i18n::review::removing_subtitle(done, summary.total, locale);
    let subtitle = if let Some(stage) = &app.run_stage {
        format!("{stage} \u{00b7} {progress_subtitle}")
    } else {
        progress_subtitle
    };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header(
            crate::i18n::review::removing_title(locale),
            &subtitle,
            &theme,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(space::MD)
                .p(space::LG)
                .flex_1()
                .min_h_0()
                .child(widgets::meter_row(
                    crate::i18n::review::progress_label(locale),
                    crate::i18n::review::progress_value(
                        summary.removed,
                        &human_bytes(summary.bytes),
                        locale,
                    ),
                    progress,
                    if app.removal_mode == RemovalMode::Permanent {
                        theme.danger
                    } else {
                        theme.accent
                    },
                    cx,
                ))
                .children(
                    app.space.map(|space| {
                        widgets::space_meter_in(space, 0, locale, cx)
                    }),
                )
                .child(log),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::LG)
                .px(space::LG)
                .py(space::SM)
                .border_t_1()
                .border_color(theme.divider())
                .children(app.run.is_some().then(|| {
                    widgets::hint(
                        "esc",
                        crate::i18n::review::stop_hint(locale),
                        cx,
                    )
                })),
        )
}

fn run_log_display_name(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    if text.starts_with("docker: ") {
        text.into_owned()
    } else {
        short_name(path)
    }
}

// ── done ────────────────────────────────────────────────────────────────

fn done(app: &Ruum, cx: &gpui_kit::Context<'_, Ruum>) -> Div {
    let locale = app.locale;
    let theme = cx.omarchy().clone();
    let summary = app.run_summary.clone();
    let measured = match (app.space_baseline, app.space) {
        (Some(before), Some(after)) => Some(
            after
                .available
                .cast_signed()
                .saturating_sub(before.available.cast_signed()),
        ),
        _ => None,
    };

    let mut failures = div().flex().flex_col().gap(space::XXS);
    for (path, outcome) in app
        .run_log
        .iter()
        .filter(|(_, outcome)| outcome.is_err())
        .take(40)
    {
        failures = failures.child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .text_size(text::CAPTION)
                .child(
                    div()
                        .text_color(theme.danger)
                        .child(run_log_display_name(path)),
                )
                .child(div().text_color(theme.secondary).child(
                    outcome.as_ref().err().cloned().unwrap_or_default(),
                )),
        );
    }

    let mut body = div()
        .flex()
        .flex_col()
        .gap(space::MD)
        .p(space::LG)
        .flex_1()
        .min_h_0()
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::XXL)
                .child(widgets::stat_colored(
                    crate::i18n::review::stat_removed(locale),
                    crate::i18n::review::stat_removed_value(
                        summary.removed,
                        locale,
                    ),
                    theme.success,
                    cx,
                ))
                .child(widgets::stat(
                    crate::i18n::review::stat_bytes_claimed(locale),
                    human_bytes(summary.bytes),
                    cx,
                ))
                .child(widgets::stat_colored(
                    crate::i18n::review::stat_failed(locale),
                    format!("{}", summary.failed),
                    if summary.failed > 0 {
                        theme.danger
                    } else {
                        theme.secondary
                    },
                    cx,
                ))
                .children(measured.map(|delta| {
                    widgets::stat_colored(
                        crate::i18n::review::stat_volume_freed(locale),
                        if delta >= 0 {
                            format!("+{}", human_bytes(delta.unsigned_abs()))
                        } else {
                            format!("-{}", human_bytes(delta.unsigned_abs()))
                        },
                        if delta >= 0 {
                            theme.success
                        } else {
                            theme.warning
                        },
                        cx,
                    )
                })),
        );

    if let Some(space) = app.space {
        body = body.child(widgets::space_meter_in(space, 0, locale, cx));
    }
    let show_file_rescan_actions =
        app.done_return_screen == Screen::Explore && app.tree_stale;
    if show_file_rescan_actions {
        body = body.child(
            div()
                .debug_selector(|| "done-stale-note".into())
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::review::done_stale_note(locale)),
        );
    }
    if summary.failed > 0 {
        body = body
            .child(separator(cx))
            .child(widgets::section(
                crate::i18n::review::what_could_not_be_removed(locale),
                cx,
            ))
            .child(failures);
    }

    let mut footer = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::LG)
        .px(space::LG)
        .py(space::SM)
        .border_t_1()
        .border_color(theme.divider())
        .child(
            // An acknowledgement: the result is already on screen.
            button(
                "continue",
                crate::i18n::review::done_title(locale),
                ButtonVariant::Primary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.finish_done_screen(cx);
                window.focus(&this.focus, cx);
            })),
        )
        .child(widgets::hint(
            "enter",
            crate::i18n::review::continue_hint(locale),
            cx,
        ));
    if app.done_return_screen == Screen::Explore {
        footer = footer
            .child(
                div().debug_selector(|| "done-rescan".into()).child(
                    button(
                        "done-rescan",
                        crate::i18n::review::done_rescan_button(locale),
                        ButtonVariant::Secondary,
                        cx,
                    )
                    .on_click(cx.listener(
                        |this, _, window, cx| {
                            this.finish_done_and_rescan(cx);
                            window.focus(&this.focus, cx);
                        },
                    )),
                ),
            )
            .child(widgets::hint(
                "r",
                crate::i18n::review::done_rescan_hint(locale),
                cx,
            ));
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(screen_header(
            crate::i18n::review::done_title(locale),
            crate::i18n::review::done_subtitle(locale),
            &theme,
            cx,
        ))
        .child(body)
        .child(footer)
}

// ── shared ──────────────────────────────────────────────────────────────

fn screen_header(
    title: &str,
    subtitle: &str,
    theme: &Theme,
    cx: &gpui_kit::App,
) -> Div {
    let _ = cx;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(space::MD)
        .px(space::LG)
        .py(space::MD)
        .border_b_1()
        .border_color(theme.divider())
        .child(
            div()
                .text_size(text::TITLE)
                .font_weight(FontWeight::BOLD)
                .text_color(theme.bright)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(subtitle.to_string()),
        )
}

/// A tooltip that follows the cursor above everything else in the window.
///
/// It is a layer of the root view rather than a child of the treemap, so it is
/// never clipped at the edge of the mosaic, and it tracks the pointer the
/// hover logic already maintains, so it cannot lag behind the tile it
/// describes.
pub(crate) fn cursor_tooltip(
    app: &Ruum,
    window: &Window,
    cx: &gpui_kit::App,
) -> Option<Div> {
    // Placement is in pixels because the pointer is; the card's own size and
    // gaps come from the rem scale so they follow interface zoom.
    const HEIGHT_REMS: f32 = 6.5;
    let rem = window.rem_size().as_f32();
    let width = size::TOOLTIP.0 * rem;
    let height = HEIGHT_REMS * rem;
    let gap = space::MD.0 * rem;
    let edge = space::XS.0 * rem;

    let pointer = app.pointer?;
    let content = hover_tooltip(app, cx)?;
    let origin = app.treemap_origin.get();
    let window_size = window.bounds().size;
    let (chrome_left, chrome_top, chrome_right, chrome_bottom) =
        crate::window_chrome::window_content_margins(window);
    let content_w =
        (window_size.width.as_f32() - chrome_left - chrome_right).max(0.0);
    let content_h =
        (window_size.height.as_f32() - chrome_top - chrome_bottom).max(0.0);

    // Flip to the other side of the pointer rather than overflow the window.
    let anchor_x = origin.x.as_f32() + pointer.x.as_f32() - chrome_left;
    let anchor_y = origin.y.as_f32() + pointer.y.as_f32() - chrome_top;
    let x = if anchor_x + gap + width > content_w {
        (anchor_x - gap - width).max(edge)
    } else {
        anchor_x + gap
    };
    let y = if anchor_y + gap + height > content_h {
        (anchor_y - gap - height).max(edge)
    } else {
        anchor_y + gap
    };

    Some(
        card_surface(cx)
            .absolute()
            .left(px(x))
            .top(px(y))
            .child(content),
    )
}

/// The same surface treatment as Omarchy's tooltip, square and bordered,
/// so an anchored surface of this app does not drift from the system's.
/// Translucent so the mosaic stays visible underneath it.
fn card_surface(cx: &gpui_kit::App) -> Div {
    let theme = cx.omarchy();
    div()
        .w(size::TOOLTIP)
        .flex()
        .flex_col()
        .gap(space::XS)
        .px(space::SM)
        .py(space::SM)
        .border_1()
        .border_color(theme.control_border())
        .bg(theme.background.opacity(0.93))
        .text_color(theme.foreground)
        .font_family(theme.font.clone())
        .text_size(text::CAPTION)
}

/// The card under `<` or `>` while it is hovered: what hovering a tile
/// shows, for the directory the button goes to, so where it leads is known
/// before going. Drawn by the app rather than as a tooltip, which GPUI puts
/// at the pointer, over the button itself.
fn history_card(app: &Ruum, back: bool, cx: &gpui_kit::App) -> Div {
    let locale = app.locale;
    let (label, keys) = if back {
        (
            crate::i18n::review::history_back_label(locale),
            crate::i18n::review::history_back_keys(locale),
        )
    } else {
        (
            crate::i18n::review::history_forward_label(locale),
            crate::i18n::review::history_forward_keys(locale),
        )
    };
    let card = app
        .history_target(back)
        .and_then(|(_, crumbs)| node_card(app, &crumbs, keys, cx));
    card_surface(cx)
        .debug_selector(|| "history-tip".into())
        .map(|surface| match card {
            Some(card) => surface.child(card),
            // Nowhere to go: the button is disabled; say what it is for.
            None => surface.child(format!("{label} \u{00b7} {keys}")),
        })
}

/// The tooltip content for the hovered tile: everything the tile cannot show.
pub(crate) fn hover_tooltip(app: &Ruum, cx: &gpui_kit::App) -> Option<Div> {
    let crumbs = app.hovered.as_deref()?;
    let is_dir = app.node_at(crumbs)?.is_dir();
    let keys = crate::i18n::explore::scanning::hover_keys(is_dir, app.locale);
    node_card(app, crumbs, keys, cx)
}

/// What is known about the node at `crumbs`, as a card: name, path, size and
/// share, counts, and badges, with `keys` for what can be done from there.
fn node_card(
    app: &Ruum,
    crumbs: &[usize],
    keys: &str,
    cx: &gpui_kit::App,
) -> Option<Div> {
    let theme = cx.omarchy();
    let node = app.node_at(crumbs)?;
    let path = app.path_at(crumbs);
    let parent = crumbs
        .split_last()
        .map_or_else(Vec::new, |(_, rest)| rest.to_vec());
    let parent_value = app.node_at(&parent).map_or(0, |node| node.bytes);
    let marked = path.as_deref().is_some_and(|path| app.marks.contains(path));
    let removed = path
        .as_deref()
        .is_some_and(|path| app.is_path_removed(path));
    let hidden = node.name.starts_with('.');
    let covered = marks_ancestor(app, path.as_deref());

    let mut tip = div()
        .flex()
        .flex_col()
        .gap(space::XS)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::XS)
                .child(
                    gpui_omarchy::icon(if node.is_dir() {
                        gpui_omarchy::IconName::FolderOpen
                    } else {
                        gpui_omarchy::IconName::File
                    })
                    .size(icon::SM)
                    .text_color(theme.secondary),
                )
                .child(
                    div()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.bright)
                        .child(node.name.to_string()),
                ),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(path.as_deref().map_or_else(String::new, |path| {
                    crate::marks::display_path(path, app.home.as_deref())
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(space::SM)
                .child(
                    div()
                        .text_size(text::TITLE)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.bright)
                        .child(human_bytes(node.bytes)),
                )
                .child(widgets::glyph_bar(
                    node.bytes,
                    parent_value.max(1),
                    10,
                    theme.secondary,
                    cx,
                ))
                .child(
                    div()
                        .text_size(text::CAPTION)
                        .text_color(theme.secondary)
                        .child(widgets::percent(node.bytes, parent_value)),
                ),
        )
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::scanning::node_card_counts(
                    node.files,
                    u64::from(node.dirs)
                        .saturating_sub(u64::from(node.is_dir())),
                    &human_bytes(node.own_bytes()),
                    app.locale,
                )),
        );

    let mut badges = div().flex().flex_row().gap(space::XS).flex_wrap();
    if removed {
        badges = badges.child(widgets::chip(
            crate::i18n::explore::panel::badge_removed(app.locale),
            theme.secondary,
            cx,
        ));
    }
    if hidden {
        badges = badges.child(widgets::chip(
            crate::i18n::explore::scanning::badge_hidden(app.locale),
            theme.secondary,
            cx,
        ));
    }
    if marked {
        badges = badges.child(widgets::chip(
            crate::i18n::explore::scanning::badge_marked_for_removal(
                app.locale,
            ),
            theme.danger,
            cx,
        ));
    }
    if let Some(ancestor) = covered {
        badges = badges.child(widgets::chip(
            crate::i18n::explore::scanning::badge_inside_marked(
                &ancestor, app.locale,
            ),
            theme.secondary,
            cx,
        ));
    }
    tip = tip.child(badges);
    tip = tip.child(
        div()
            .text_size(text::CAPTION)
            .text_color(theme.secondary.opacity(0.7))
            .child(keys.to_string()),
    );
    Some(tip)
}

fn help_overlay(app: &Ruum, cx: &Context<'_, Ruum>) -> impl IntoElement {
    let theme = cx.omarchy();
    let rows = crate::i18n::explore::help::help_rows(app.locale);

    let mut keys = div().flex().flex_col().gap(space::SM);
    for (key, label) in rows {
        if key.is_empty() && label.is_empty() {
            continue;
        }
        keys = keys.child(
            div()
                .flex()
                .flex_row()
                .gap(space::MD)
                .items_center()
                .child(
                    div()
                        .w(size::KEY_LANE)
                        .flex_shrink_0()
                        .text_size(text::CAPTION)
                        .text_color(theme.accent)
                        .child(key.to_string()),
                )
                .child(
                    div()
                        .text_size(text::BODY)
                        .text_color(theme.foreground)
                        .child(label.to_string()),
                ),
        );
    }

    let close_tip = crate::i18n::explore::close_help_tooltip(app.locale);
    let card = div()
        .flex()
        .flex_col()
        .gap(space::MD)
        .w(size::HELP)
        .p(space::XL)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(space::SM)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(space::SM)
                        .child(
                            gpui_omarchy::icon(
                                gpui_omarchy::IconName::Keyboard,
                            )
                            .size(icon::MD)
                            .text_color(theme.accent),
                        )
                        .child(
                            div()
                                .text_size(text::TITLE)
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.bright)
                                .child(crate::i18n::explore::help::help_title(
                                    app.locale,
                                )),
                        ),
                )
                .child(
                    div().debug_selector(|| "help-close".into()).child(
                        with_tooltip(
                            gpui_omarchy::icon_button(
                                "help-close",
                                IconName::Close,
                                close_tip,
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .tab_stop(false)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.show_help = false;
                                    cx.notify();
                                    window.focus(&this.focus, cx);
                                },
                            )),
                            close_tip,
                        ),
                    ),
                ),
        )
        .child(keys)
        .child(
            div()
                .text_size(text::CAPTION)
                .text_color(theme.secondary)
                .child(crate::i18n::explore::help::help_footer(
                    &app.root_path.display().to_string(),
                    app.options.metric.label_in(app.locale),
                    app.locale,
                )),
        );

    let entity = cx.entity().downgrade();
    let focus = app.focus.clone();
    centred_popup(card, move |_, window, cx| {
        let _ = entity.update(cx, |this, cx| {
            this.show_help = false;
            cx.notify();
        });
        window.focus(&focus, cx);
    })
    .bg(theme.background.opacity(0.86))
}

fn switch_root_button(app: &Ruum, cx: &Context<'_, Ruum>) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .debug_selector(|| "trail-switch-root".into())
        .child(with_tooltip(
            gpui_omarchy::icon_button(
                "trail-switch-root",
                IconName::FolderOpen,
                crate::i18n::explore::switch_directory_tooltip(app.locale),
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_volumes(cx);
                this.apply_focus(window, cx);
            })),
            crate::i18n::explore::switch_directory_tooltip(app.locale),
        ))
}

fn rescan_button(app: &Ruum, cx: &Context<'_, Ruum>) -> impl IntoElement {
    let tip = crate::i18n::explore::rescan_tooltip(app.locale);
    let variant = if app.tree_stale && !app.is_scanning_any() {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Secondary
    };
    div()
        .flex_shrink_0()
        .debug_selector(|| "trail-rescan".into())
        .child(with_tooltip(
            gpui_omarchy::icon_button(
                "trail-rescan",
                IconName::RefreshCw,
                tip,
                variant,
                cx,
            )
            .tab_stop(false)
            .disabled(app.is_scanning_any())
            .on_click(cx.listener(|this, _, window, cx| {
                this.start_scan(cx);
                this.apply_focus(window, cx);
            })),
            tip,
        ))
}

fn explore_ai_button(app: &Ruum, cx: &Context<'_, Ruum>) -> impl IntoElement {
    let (analyzing, stage, ssh_disconnected, target_ssh_id, tooltip) =
        match &app.active_host_tab {
            HostTabKey::Local => {
                let analyzing = app.is_local_ai_analyzing(cx);
                let stage = if analyzing {
                    crate::ai_stage_for_key(
                        &crate::AiEventKey::DiskCleanupLocal,
                        cx,
                    )
                } else {
                    None
                };
                let tip = if analyzing {
                    crate::i18n::explore::ai_stage_tooltip(stage, app.locale)
                } else {
                    crate::i18n::explore::ai_analyze_local_tooltip(app.locale)
                };
                (analyzing, stage, false, None, tip)
            }
            HostTabKey::Ssh(id) => {
                let analyzing = app.ssh_analyzing_profiles.contains(id);
                let stage = if analyzing {
                    crate::ai_stage_for_key(
                        &crate::AiEventKey::DiskCleanupSsh(id.clone()),
                        cx,
                    )
                } else {
                    None
                };
                let disconnected = !app.has_connected_ssh_tab(id);
                let tip = if analyzing {
                    crate::i18n::explore::ai_stage_tooltip(stage, app.locale)
                } else if disconnected {
                    crate::i18n::explore::ai_analyze_disconnected_tooltip(
                        app.locale,
                    )
                } else {
                    crate::i18n::explore::ai_analyze_remote_tooltip(app.locale)
                };
                (analyzing, stage, disconnected, Some(id.clone()), tip)
            }
        };
    let disabled = ssh_disconnected || analyzing;
    let spin_color = cx.omarchy().foreground;
    let btn = if analyzing {
        let mut inner =
            div().flex().flex_row().items_center().gap(space::XS).child(
                crate::rail_pages::spinning_loader(
                    "trail-ai-analyze-spin",
                    spin_color,
                ),
            );
        if let Some(active_stage) = stage {
            inner = inner.child(
                div()
                    .text_size(text::CAPTION)
                    .text_color(spin_color)
                    .whitespace_nowrap()
                    .child(crate::i18n::explore::ai_stage_compact_label(
                        active_stage,
                        app.locale,
                    )),
            );
        }
        let mut b =
            button("trail-ai-analyze", "", ButtonVariant::Secondary, cx)
                .accessibility_label(tooltip)
                .justify_center()
                .child(inner);
        b = if stage.is_some() {
            b.px(space::SM).py(space::ICON_BUTTON)
        } else {
            b.p(space::ICON_BUTTON)
        };
        b
    } else {
        gpui_omarchy::icon_button(
            "trail-ai-analyze",
            IconName::Bot,
            tooltip,
            ButtonVariant::Secondary,
            cx,
        )
    }
    .disabled(disabled)
    .on_click(cx.listener(move |this, _, window, cx| {
        match &target_ssh_id {
            None => {
                this.run_ai_analysis_now(cx);
            }
            Some(id) => {
                if this.has_connected_ssh_tab(id) {
                    this.analyze_ssh_profile(id, cx);
                }
            }
        }
        this.apply_focus(window, cx);
    }));

    div()
        .flex_shrink_0()
        .debug_selector(|| "trail-ai-analyze".into())
        .child(with_tooltip(btn, tooltip))
}

fn remote_docker_button(
    app: &Ruum,
    cx: &Context<'_, Ruum>,
) -> impl IntoElement {
    let tooltip = crate::i18n::explore::remote_docker_tooltip(app.locale);
    div()
        .flex_shrink_0()
        .debug_selector(|| "remote-docker-btn".into())
        .child(with_tooltip(
            gpui_omarchy::icon_button(
                "remote-docker-btn",
                IconName::Container,
                tooltip,
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_remote_docker_modal(cx);
                this.apply_focus(window, cx);
            })),
            tooltip,
        ))
}

fn volume_picker_modal(
    app: &Ruum,
    window: &Window,
    cx: &mut Context<'_, Ruum>,
) -> AnyElement {
    let theme = cx.omarchy().clone();
    let locale = app.locale;
    let remote_alias =
        app.volume_picker_remote_profile_id.as_deref().map(|id| {
            app.ssh_profiles
                .iter()
                .find(|p| p.id == id)
                .map_or_else(|| id.to_owned(), |p| p.alias.clone())
        });
    let is_remote = remote_alias.is_some();

    let title = match remote_alias.as_deref() {
        Some(alias) => {
            crate::i18n::pages::modal_mounts_remote_title(alias, locale)
        }
        None => crate::i18n::pages::modal_mounts_local_title(locale).to_owned(),
    };
    let description = if is_remote {
        crate::i18n::pages::modal_mounts_remote_desc(locale)
    } else {
        crate::i18n::pages::modal_mounts_local_desc(locale)
    };

    let mut rows = div()
        .id("modal-volume-rows")
        .debug_selector(|| "modal-volume-rows".into())
        .flex()
        .flex_col()
        .gap(space::XS)
        .max_h(size::SOURCE_LIST_HEIGHT)
        .overflow_y_scroll();

    if app.volumes_loading {
        rows = rows.child(dialog_description(
            if is_remote {
                crate::i18n::pages::listing_remote_mounts(locale)
            } else {
                crate::i18n::pages::listing_mounts(locale)
            },
            cx,
        ));
    } else if let Some(error) = &app.volumes_error {
        rows = rows.child(
            div()
                .debug_selector(|| "modal-volumes-error".into())
                .text_color(theme.danger)
                .child(error.clone()),
        );
    } else if app.volumes.is_empty() {
        rows = rows.child(dialog_description(
            if is_remote {
                crate::i18n::pages::no_remote_mounts_listed(locale)
            } else {
                crate::i18n::pages::no_mounts_listed(locale)
            },
            cx,
        ));
    }

    for (index, volume) in app.volumes.iter().enumerate() {
        let highlighted = index == app.volume_highlight;
        let label = format!(
            "{}  ·  {}",
            volume.point.display(),
            volume
                .device
                .as_deref()
                .unwrap_or_else(|| crate::i18n::pages::mounted_volume(locale))
        );
        rows = rows.child(
            div()
                .id(ElementId::Name(format!("modal-volume-{index}").into()))
                .debug_selector(move || format!("modal-volume-{index}"))
                .px(space::MD)
                .py(space::SM)
                .rounded(space::XS)
                .text_size(text::BODY)
                .text_color(if highlighted {
                    theme.bright
                } else {
                    theme.foreground
                })
                .when(highlighted, |row| row.bg(theme.accent.opacity(0.18)))
                .hover(|row| row.bg(theme.accent.opacity(0.1)))
                .child(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.volume_highlight = index;
                    window.focus(&this.confirm_focus, cx);
                    cx.notify();
                })),
        );
    }

    let Some(path) = app.picker_path.as_ref() else {
        return div().into_any_element();
    };
    let path_submit_disabled =
        app.volumes_loading || (!is_remote && app.volumes_error.is_some());
    let list_submit_disabled = app.volumes_loading
        || app.volumes_error.is_some()
        || app.volumes.is_empty();

    let popup = dialog_popup(cx)
        .w_full()
        .child(dialog_title(title, cx))
        .child(dialog_description(description, cx))
        .child(rows)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(space::SM)
                .child(
                    gpui_omarchy::input("modal-source-path", path, window, cx)
                        .debug_selector(|| "modal-source-path".into())
                        .flex_1(),
                )
                .child(
                    div()
                        .debug_selector(|| "modal-source-scan-path".into())
                        .child(
                            button(
                                "modal-source-scan-path",
                                crate::i18n::pages::scan_directory(locale),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .disabled(path_submit_disabled)
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.choose_picker_path(cx);
                                },
                            )),
                        ),
                ),
        )
        .children(app.picker_error.as_ref().map(|error| {
            div()
                .debug_selector(|| "modal-picker-error".into())
                .text_color(theme.danger)
                .child(error.clone())
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(space::SM)
                .child(
                    div()
                        .debug_selector(|| "modal-source-cancel".into())
                        .child(
                            dialog_button(
                                "modal-source-cancel",
                                crate::i18n::review::cancel(locale),
                                ButtonVariant::Secondary,
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.close_volumes(cx);
                                    this.apply_focus(window, cx);
                                },
                            )),
                        ),
                )
                .child(
                    div().debug_selector(|| "modal-source-scan".into()).child(
                        dialog_button(
                            "modal-source-scan",
                            crate::i18n::pages::scan_selected_root(locale),
                            ButtonVariant::Primary,
                            cx,
                        )
                        .disabled(list_submit_disabled)
                        .on_click(cx.listener(
                            |this, _, window, cx| {
                                this.choose_volume(cx);
                                this.apply_focus(window, cx);
                            },
                        )),
                    ),
                ),
        );

    let card = div()
        .id("volume-picker-modal")
        .debug_selector(|| "volume-picker-modal".into())
        .track_focus(&app.confirm_focus)
        .w(size::VOLUME_MODAL)
        .max_w_full()
        .max_h_full()
        .overflow_y_scroll()
        .child(popup);

    let close = cx.entity().downgrade();
    div()
        .id("volume-picker-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.background.opacity(0.68))
        .child(centred_popup(card, move |_, window, cx| {
            let _ = close.update(cx, |this, cx| {
                this.close_volumes(cx);
                this.apply_focus(window, cx);
            });
        }))
        .into_any_element()
}
