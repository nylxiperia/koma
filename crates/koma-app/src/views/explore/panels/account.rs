use super::{AppShell, Input, Panel, input};
use crate::{
    theme::{TEXT_CONTROL, ThemePalette},
    ui::{CONTROL_HEIGHT, button, primary_button},
};
use gpui::{Div, Entity, Window, div, prelude::*, px, rems};
use koma_core::SourceId;

impl AppShell {
    pub(super) fn on_source_auth_changed(&mut self, id: &SourceId, cx: &mut Context<Self>) {
        self.invalidate_source_dialog(id);
        self.media.invalidate_source(id, cx);
        self.gallery.clear_source_remote_ids(id);
        if self.explore.active.as_ref() == Some(id) {
            self.explore.browser.reset_results();
            self.explore.browser.started = false;
            self.start_exploring(cx);
            self.gallery.reset_remote();
            self.start_favorites(cx);
        }
        cx.notify();
    }

    pub(in crate::views) fn login_source_password(
        &mut self,
        id: SourceId,
        username: &str,
        password: String,
        cx: &mut Context<Self>,
    ) {
        if self.explore.mutation.is_some() {
            return;
        }
        let username = username.trim().to_owned();
        if username.is_empty() || password.is_empty() {
            self.toast.show("请输入账号和密码。".into(), cx);
            cx.notify();
            return;
        }
        self.mutate_source_state(
            id.clone(),
            true,
            cx,
            move |m, source| m.login(source, &username, &password),
            move |shell, result, cx| {
                if (result.is_ok()
                    || shell
                        .explore
                        .loaded
                        .get(&id)
                        .is_some_and(|info| info.account_status.logged_in))
                    && let Some(Panel::Settings {
                        id: current,
                        account_pass,
                        ..
                    }) = &shell.settings.sources.panel
                    && *current == id
                    && let Some(pass) = account_pass
                {
                    pass.update(cx, |input, cx| input.set_text(String::new(), cx));
                }
                if let Err(e) = result {
                    let msg = format!("登录失败。{e}");
                    shell.toast.show(msg, cx);
                }
            },
        );
    }

    pub(in crate::views) fn login_source_cookies(
        &mut self,
        id: SourceId,
        values: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.explore.mutation.is_some() {
            return;
        }
        if values.iter().all(|v| v.trim().is_empty()) {
            let msg = "请输入 Cookie 值。".to_owned();
            self.toast.show(msg, cx);
            cx.notify();
            return;
        }
        self.mutate_source_state(
            id.clone(),
            true,
            cx,
            move |m, source| m.login_with_cookies(source, values),
            move |shell, result, cx| {
                if (result.is_ok()
                    || shell
                        .explore
                        .loaded
                        .get(&id)
                        .is_some_and(|info| info.account_status.logged_in))
                    && let Some(Panel::Settings {
                        id: current,
                        cookie_inputs,
                        ..
                    }) = &shell.settings.sources.panel
                    && *current == id
                {
                    for (_, field) in cookie_inputs {
                        field.update(cx, |input, cx| input.set_text(String::new(), cx));
                    }
                }
                if let Err(e) = result {
                    let msg = format!("Cookie 登录失败。{e}");
                    shell.toast.show(msg, cx);
                }
            },
        );
    }

    pub(in crate::views) fn logout_source(&mut self, id: SourceId, cx: &mut Context<Self>) {
        if self.explore.mutation.is_some() {
            return;
        }
        self.mutate_source_state(
            id.clone(),
            true,
            cx,
            crate::sources::SourceManager::logout,
            move |shell, result, cx| {
                if (result.is_ok()
                    || shell
                        .explore
                        .loaded
                        .get(&id)
                        .is_none_or(|info| !info.account_status.logged_in))
                    && let Some(Panel::Settings {
                        id: current,
                        account_pass,
                        cookie_inputs,
                        ..
                    }) = &shell.settings.sources.panel
                    && *current == id
                {
                    if let Some(pass) = account_pass {
                        pass.update(cx, |input, cx| input.set_text(String::new(), cx));
                    }
                    for (_, field) in cookie_inputs {
                        field.update(cx, |input, cx| input.set_text(String::new(), cx));
                    }
                }
                match result {
                    Ok((_, Some(err))) => {
                        let msg = format!("已清除本地登录态，但远端退出失败。{err}");
                        shell.toast.show(msg, cx);
                    }
                    Ok((_, None)) => {}
                    Err(e) => {
                        let msg = format!("退出登录失败。{e}");
                        shell.toast.show(msg, cx);
                    }
                }
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn source_account_section(
        &self,
        id: &SourceId,
        info: &crate::sources::SourceInfo,
        user_input: Option<&Entity<Input>>,
        pass_input: Option<&Entity<Input>>,
        cookie_inputs: &[(String, Entity<Input>)],
        palette: ThemePalette,
        window: Option<&Window>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let account = &info.account;
        if !account.has_password_login && cookie_inputs.is_empty() && !account.has_webview_login {
            return None;
        }
        let busy = self.explore.mutation.is_some();
        let mut box_el = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .mb(px(8.))
            .rounded(px(10.))
            .bg(palette.surface)
            .text_size(rems(TEXT_CONTROL));
        if info.account_status.logged_in {
            let status_text = match &info.account_status.username {
                Some(name) => format!("已登录账号：{name}"),
                None => "已登录账号".to_owned(),
            };
            let source_id = id.clone();
            box_el = box_el.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().flex_1().min_w_0().truncate().child(status_text))
                    .child(
                        button(
                            "source-logout",
                            "退出登录",
                            palette,
                            !busy,
                            cx.listener(move |shell, _, _, cx| {
                                shell.logout_source(source_id.clone(), cx);
                            }),
                        )
                        .h(CONTROL_HEIGHT)
                        .px(px(12.))
                        .child("退出登录"),
                    ),
            );
        } else if let (Some(u), Some(p)) = (user_input, pass_input) {
            let u_submit = u.clone();
            let p_submit = p.clone();
            let id_submit = id.clone();
            let u_btn = u.clone();
            let p_btn = p.clone();
            let id_btn = id.clone();
            box_el = box_el
                .child(div().text_color(palette.muted).child(
                    if info.descriptor.capabilities.favorites {
                        "登录账号以同步云端收藏"
                    } else {
                        "登录账号"
                    },
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(input::field(
                            u,
                            "账号 / 邮箱",
                            palette,
                            window,
                            cx,
                            |_, _, _| {},
                        ))
                        .child(input::field(
                            p,
                            "密码",
                            palette,
                            window,
                            cx,
                            move |shell, _, cx| {
                                let user = u_submit.read(cx).text.clone();
                                let pass = p_submit.read(cx).text.clone();
                                shell.login_source_password(id_submit.clone(), &user, pass, cx);
                            },
                        ))
                        .child(
                            primary_button(
                                "source-login",
                                "登录",
                                palette,
                                !busy,
                                cx.listener(move |shell, _, _, cx| {
                                    let user = u_btn.read(cx).text.clone();
                                    let pass = p_btn.read(cx).text.clone();
                                    shell.login_source_password(id_btn.clone(), &user, pass, cx);
                                }),
                            )
                            .h(CONTROL_HEIGHT)
                            .px(px(12.))
                            .child("登录"),
                        ),
                );
        } else if !cookie_inputs.is_empty() {
            box_el = box_el.child(div().text_color(palette.muted).child(
                if info.descriptor.capabilities.favorites {
                    "使用 Cookie 登录以同步云端收藏"
                } else {
                    "使用 Cookie 登录"
                },
            ));
            for (name, field_entity) in cookie_inputs {
                box_el = box_el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(120.))
                                .flex_none()
                                .truncate()
                                .text_color(palette.muted)
                                .child(name.clone()),
                        )
                        .child(input::field(
                            field_entity,
                            "输入值",
                            palette,
                            window,
                            cx,
                            |_, _, _| {},
                        )),
                );
            }
            let entities: Vec<_> = cookie_inputs.iter().map(|(_, e)| e.clone()).collect();
            let id_btn = id.clone();
            box_el = box_el.child(
                div().flex().justify_end().child(
                    primary_button(
                        "source-cookie-login",
                        "验证并登录",
                        palette,
                        !busy,
                        cx.listener(move |shell, _, _, cx| {
                            let vals = entities.iter().map(|e| e.read(cx).text.clone()).collect();
                            shell.login_source_cookies(id_btn.clone(), vals, cx);
                        }),
                    )
                    .h(CONTROL_HEIGHT)
                    .px(px(12.))
                    .child("验证并登录"),
                ),
            );
        } else {
            box_el = box_el.child(div().text_color(palette.muted).child(
                if info.descriptor.capabilities.favorites {
                    "此漫画源仅支持网页端登录，暂不支持自动同步云端收藏。"
                } else {
                    "此漫画源仅支持网页端登录。"
                },
            ));
        }
        Some(box_el)
    }
}
