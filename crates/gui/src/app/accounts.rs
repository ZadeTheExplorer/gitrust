//! GitHub / GitLab sign-in window and the clone dialog's "From account" tab.
//! All network and keychain work runs on the worker (`Job::SignIn` etc.).

use super::*;
use gitrust_core::accounts::TokenSource;

impl GitrustApp {
    pub(super) fn open_clone(&mut self) {
        self.clone.open = true;
        if self.clone.from_account {
            self.ensure_account_repos();
        }
    }

    pub(super) fn open_accounts_window(&mut self) {
        self.acct.window_open = true;
        self.acct.error = None;
        self.reload_accounts();
    }

    fn reload_accounts(&mut self) {
        self.acct.loading = true;
        self.worker.run(Job::Accounts);
    }

    /// Accounts that currently have a token.
    fn usable_accounts(&self) -> Vec<Account> {
        self.acct
            .list
            .iter()
            .flatten()
            .filter(|s| s.source.is_some())
            .map(|s| s.account.clone())
            .collect()
    }

    /// Loads the account list, then the current account's repositories.
    pub(super) fn ensure_account_repos(&mut self) {
        if self.acct.list.is_none() {
            if !self.acct.loading {
                self.reload_accounts();
            }
            return;
        }
        let usable = self.usable_accounts();
        if self.acct.current >= usable.len() {
            self.acct.current = 0;
        }
        let Some(account) = usable.get(self.acct.current).cloned() else {
            self.acct.repos_for = None;
            self.acct.repos = None;
            return;
        };
        if self.acct.repos_for.as_ref() != Some(&account) {
            self.acct.repos_for = Some(account.clone());
            self.acct.repos = None;
            self.acct.selected = None;
            self.worker.run(Job::RemoteRepos { account });
        }
    }

    pub(super) fn on_accounts(&mut self, list: Vec<AccountStatus>) {
        self.acct.list = Some(list);
        self.acct.loading = false;
        if self.clone.open && self.clone.from_account {
            self.ensure_account_repos();
        }
    }

    pub(super) fn on_signed_in(&mut self, result: Result<(Account, TokenSource), String>) {
        self.acct.signing_in = false;
        match result {
            Ok((account, source)) => {
                self.acct.token.clear();
                self.acct.error = None;
                self.notify(
                    format!(
                        "Signed in to {} (token from {})",
                        account.label(),
                        source.label(account.provider)
                    ),
                    false,
                );
                // Force a reload of the repo list for the new login.
                self.acct.repos_for = None;
                self.reload_accounts();
            }
            Err(e) => self.acct.error = Some(e),
        }
    }

    pub(super) fn on_signed_out(&mut self, result: Result<Account, String>) {
        match result {
            Ok(account) => {
                self.notify(format!("Signed out of {}", account.label()), false);
                self.acct.repos_for = None;
                self.acct.repos = None;
                self.reload_accounts();
            }
            Err(e) => self.notify(e, true),
        }
    }

    fn filtered_account_repos(&self) -> Vec<&RemoteRepo> {
        let q = self.acct.filter.trim().to_lowercase();
        match &self.acct.repos {
            Some(Ok(repos)) => repos
                .iter()
                .filter(|r| q.is_empty() || r.full_name.to_lowercase().contains(&q))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn repo_url(&self, r: &RemoteRepo) -> String {
        if self.acct.ssh {
            r.ssh_url.clone()
        } else {
            r.clone_url.clone()
        }
    }

    pub(super) fn selected_account_clone_url(&self) -> Option<String> {
        let sel = self.acct.selected.as_ref()?;
        self.filtered_account_repos()
            .into_iter()
            .find(|r| &r.full_name == sel)
            .map(|r| self.repo_url(r))
    }

    /// The "From account" tab. Returns `(url, true)` on double-click.
    pub(super) fn account_repo_picker(&mut self, ui: &mut Ui) -> Option<(String, bool)> {
        let usable = self.usable_accounts();
        if self.acct.list.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking your accounts…");
            });
            return None;
        }
        if usable.is_empty() {
            ui.label("Sign in to GitHub or GitLab to pick from your repositories.");
            ui.label(
                RichText::new(
                    "A GitHub CLI login (gh auth login) or GITHUB_TOKEN is picked up automatically.",
                )
                .small()
                .color(theme::TEXT_DIM),
            );
            ui.add_space(4.0);
            if ui.button("Sign in…").clicked() {
                self.open_accounts_window();
            }
            return None;
        }

        let mut switch_to = None;
        ui.horizontal(|ui| {
            ui.label("Account");
            let cur = usable
                .get(self.acct.current)
                .map(Account::label)
                .unwrap_or_default();
            egui::ComboBox::from_id_salt("clone-account")
                .selected_text(cur)
                .width(300.0)
                .show_ui(ui, |ui| {
                    for (i, a) in usable.iter().enumerate() {
                        if ui
                            .selectable_label(i == self.acct.current, a.label())
                            .clicked()
                        {
                            switch_to = Some(i);
                        }
                    }
                });
            if ui.small_button("Manage…").clicked() {
                self.open_accounts_window();
            }
        });
        if let Some(i) = switch_to
            && i != self.acct.current
        {
            self.acct.current = i;
            self.ensure_account_repos();
        }

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.acct.filter)
                    .hint_text("Filter repositories")
                    .desired_width(380.0),
            );
            ui.selectable_value(&mut self.acct.ssh, false, "HTTPS");
            ui.selectable_value(&mut self.acct.ssh, true, "SSH");
        });

        let mut out = None;
        let mut retry = false;
        let mut resign = false;
        match &self.acct.repos {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading repositories…");
                });
            }
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(theme::REMOVED));
                ui.horizontal(|ui| {
                    retry = ui.button("Retry").clicked();
                    resign = ui.button("Sign in again…").clicked();
                });
            }
            Some(Ok(_)) => {
                let repos: Vec<RemoteRepo> =
                    self.filtered_account_repos().into_iter().cloned().collect();
                ScrollArea::vertical()
                    .max_height(300.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if repos.is_empty() {
                            ui.label(
                                RichText::new("No matching repositories").color(theme::TEXT_DIM),
                            );
                        }
                        for r in &repos {
                            let sel = self.acct.selected.as_deref() == Some(r.full_name.as_str());
                            let mut text = r.full_name.clone();
                            if r.private {
                                text.push_str("  · private");
                            }
                            if r.fork {
                                text.push_str("  · fork");
                            }
                            let mut resp = ui.selectable_label(sel, text);
                            if let Some(d) = &r.description {
                                resp = resp.on_hover_text(d);
                            }
                            if resp.clicked() {
                                self.acct.selected = Some(r.full_name.clone());
                            }
                            if resp.double_clicked() {
                                out = Some((self.repo_url(r), true));
                            }
                        }
                    });
            }
        }
        if retry {
            self.acct.repos_for = None;
            self.ensure_account_repos();
        }
        if resign {
            if let Some(a) = usable.get(self.acct.current) {
                self.acct.gitlab = a.provider == Provider::GitLab;
                self.acct.host = a.host.clone();
            }
            self.open_accounts_window();
        }
        out
    }

    pub(super) fn accounts_window(&mut self, ctx: &egui::Context) {
        if !self.acct.window_open {
            return;
        }
        let mut open = true;
        let mut sign_out = None;
        let mut submit: Option<Option<String>> = None;
        egui::Window::new("Accounts")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_width(520.0);
                match &self.acct.list {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Checking your accounts…");
                        });
                    }
                    Some(list) if list.is_empty() => {
                        ui.label(RichText::new("Not signed in.").color(theme::TEXT_DIM));
                    }
                    Some(list) => {
                        for st in list {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(st.account.label()).strong());
                                match st.source {
                                    Some(src) => ui.label(
                                        RichText::new(format!(
                                            "token from {}",
                                            src.label(st.account.provider)
                                        ))
                                        .small()
                                        .color(theme::TEXT_DIM),
                                    ),
                                    None => ui.label(
                                        RichText::new("token missing: sign in again")
                                            .small()
                                            .color(theme::REMOVED),
                                    ),
                                };
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("Sign out").clicked() {
                                        sign_out = Some(st.account.clone());
                                    }
                                });
                            });
                        }
                    }
                }
                ui.separator();
                ui.label(RichText::new("Sign in").strong());
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.acct.gitlab, false, "GitHub");
                    ui.selectable_value(&mut self.acct.gitlab, true, "GitLab");
                });
                let provider = if self.acct.gitlab {
                    Provider::GitLab
                } else {
                    Provider::GitHub
                };
                let saved: Vec<Account> = self
                    .acct
                    .list
                    .iter()
                    .flatten()
                    .map(|s| s.account.clone())
                    .collect();
                if let Some(old) = gitrust_core::accounts::would_replace(&saved, provider) {
                    ui.label(
                        RichText::new(gitrust_core::accounts::replace_note(old))
                            .small()
                            .color(theme::TEXT_DIM),
                    );
                }
                if self.acct.gitlab {
                    ui.label("Server");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.acct.host)
                            .hint_text("gitlab.example.com  (or gitlab.com)")
                            .desired_width(f32::INFINITY),
                    );
                }
                let host = if self.acct.gitlab {
                    gitrust_core::accounts::normalize_host(&self.acct.host).ok()
                } else {
                    Some("github.com".to_string())
                };
                ui.label("Personal access token");
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.acct.token)
                        .password(true)
                        .hint_text("paste token")
                        .desired_width(f32::INFINITY),
                );
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                ui.label(
                    RichText::new(format!(
                        "Scopes: {}. Create one at {}",
                        provider.token_scopes(),
                        provider.token_page(host.as_deref().unwrap_or("<server>"))
                    ))
                    .small()
                    .color(theme::TEXT_DIM),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let can = host.is_some() && !self.acct.signing_in;
                    let has_token = !self.acct.token.trim().is_empty();
                    if ui
                        .add_enabled(
                            can && has_token,
                            egui::Button::new(RichText::new("Sign in").color(Color32::BLACK))
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                        || (enter && can && has_token)
                    {
                        submit = Some(Some(self.acct.token.trim().to_string()));
                    }
                    let existing = match provider {
                        Provider::GitHub => "Use gh / GITHUB_TOKEN",
                        Provider::GitLab => "Use glab / GITLAB_TOKEN",
                    };
                    if ui
                        .add_enabled(can, egui::Button::new(existing))
                        .on_hover_text("Adopt an existing login without pasting a token")
                        .clicked()
                    {
                        submit = Some(None);
                    }
                    if self.acct.signing_in {
                        ui.spinner();
                    }
                });
                if self.acct.gitlab
                    && host.is_none()
                    && !self.acct.host.trim().is_empty()
                    && let Err(e) = gitrust_core::accounts::normalize_host(&self.acct.host)
                {
                    ui.label(RichText::new(e).color(theme::REMOVED));
                }
                if let Some(e) = &self.acct.error {
                    ui.label(RichText::new(e).color(theme::REMOVED));
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Tokens live in your OS keychain, never in gitrust's files. Push, pull \
                         and fetch to a signed-in server use its token over HTTPS, so you aren't \
                         asked to sign in again; other servers use ssh-agent and your git \
                         credential helper.",
                    )
                    .small()
                    .color(theme::TEXT_DIM),
                );
            });
        if let Some(account) = sign_out {
            self.worker.run(Job::SignOut { account });
        }
        if let Some(token) = submit {
            let provider = if self.acct.gitlab {
                Provider::GitLab
            } else {
                Provider::GitHub
            };
            self.acct.signing_in = true;
            self.acct.error = None;
            self.worker.run(Job::SignIn {
                provider,
                host: self.acct.host.clone(),
                token,
            });
        }
        if !open || (!self.acct.signing_in && ctx.input(|i| i.key_pressed(Key::Escape))) {
            self.acct.window_open = false;
            self.acct.token.clear();
        }
    }
}
