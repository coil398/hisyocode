use super::*;

fn split_mention(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('@')?;
    let end = text.find(char::is_whitespace)?;
    let (token, task) = text.split_at(end);
    let task = task.trim();
    (!token.is_empty() && !task.is_empty() && !token.contains(['/', '\\'])).then_some((token, task))
}

impl RootView {
    fn delegation_tokens(&self) -> BTreeMap<String, Option<Target>> {
        let mut tokens = BTreeMap::new();
        if self.displayed_key().is_none()
            || self.displaying_hermes()
            || self.composer_answers_question()
            || self.queue_editing.is_some()
        {
            return tokens;
        }
        let location = if self.remote_selected.is_none() {
            self.composer_location()
        } else {
            Location::Native
        };
        let mut places = vec![(
            String::new(),
            Destination {
                location,
                remote: None,
            },
        )];
        let pc_token = |name: &str| {
            name.split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase()
        };
        for panel in self.remotes.iter().filter(|panel| panel.connected()) {
            let remote = Some(panel.remote.id.clone());
            let destination = Destination {
                location: Location::Native,
                remote,
            };
            let name = pc_token(&panel.remote.name);
            if !name.is_empty() && !name.contains([':', '/', '\\']) {
                places.push((format!("{name}:"), destination.clone()));
            }
            let id = panel.remote.id.to_lowercase();
            if id != name {
                places.push((format!("{id}:"), destination));
            }
        }
        for (prefix, destination) in places {
            for provider in self.fanout_providers(&destination) {
                let target = Target {
                    destination: destination.clone(),
                    provider: ProviderId(provider.clone()),
                    model: None,
                };
                // An explicit provider token takes precedence over a model with the same name.
                let name = format!("{prefix}{}", provider.to_lowercase());
                insert_token(&mut tokens, name, target);
            }
        }
        let providers = tokens.clone();
        for (name, target) in providers
            .iter()
            .filter_map(|(name, target)| target.as_ref().map(|target| (name, target)))
        {
            let prefix = name
                .strip_suffix(&target.provider.0.to_lowercase())
                .unwrap_or("");
            if let Some(models) = self
                .fanout_catalog(&target.destination)
                .get(&target.provider.0, &target.destination.location)
            {
                for model in &models.models {
                    if model.id.contains(char::is_whitespace) || model.id.contains(['/', '\\']) {
                        continue;
                    }
                    let name = format!("{prefix}{}", model.id.to_lowercase());
                    if !providers.contains_key(&name) {
                        insert_token(
                            &mut tokens,
                            name,
                            Target {
                                model: Some(model.id.clone()),
                                ..target.clone()
                            },
                        );
                    }
                }
            }
        }
        tokens
    }

    fn delegate_mention_target(&self, token: &str) -> Option<Target> {
        self.delegation_tokens()
            .remove(&token.to_lowercase())
            .flatten()
    }

    fn delegation_path_collision(&self, token: &str) -> bool {
        let Some(cwd) = self.active_cwd() else {
            return false;
        };
        ProjectDirectory::new(&cwd, self.composer_location())
            .ok()
            .and_then(|project| hisyocode_core::project::project_files::filesystem_root(&project).ok())
            .is_some_and(|root| root.join(token).exists())
    }

    pub(in crate::root) fn delegate_mention_items(&self, query: &str) -> Vec<(String, String)> {
        let query = query.to_lowercase();
        self.delegation_tokens()
            .into_iter()
            .filter(|(token, _)| {
                token.starts_with(&query) && !self.indexed_mention_path_exists(token)
            })
            .filter_map(|(token, target)| {
                let target = target?;
                let label = self.fanout_location_label(
                    &target.destination.location,
                    target.destination.remote.as_deref(),
                );
                Some((
                    format!("@{token}"),
                    format!(
                        "子に任せる · {label} / {}",
                        crate::live::provider_label(&target.provider.0)
                    ),
                ))
            })
            .take(8)
            .collect()
    }

    pub(in crate::root) fn delegation_mention_notice(&self) -> Option<String> {
        let leading = self.composer.draft.strip_prefix('@')?;
        let token = leading
            .split(char::is_whitespace)
            .next()
            .filter(|token| !token.is_empty())?;
        if token.contains(['/', '\\']) || self.indexed_mention_path_exists(token) {
            return None;
        }
        let target = self.delegate_mention_target(token)?;
        let label = self.fanout_location_label(
            &target.destination.location,
            target.destination.remote.as_deref(),
        );
        let ai = crate::live::provider_label(&target.provider.0);
        let model = target
            .model
            .map_or_else(String::new, |model| format!("（{model}）"));
        Some(format!(
            "{label} · {ai}{model}の子スレッドに任せます。今の会話のモデルは変わりません"
        ))
    }

    pub(in crate::root) fn try_mention_delegation(&mut self, open_new: bool) -> Option<Result<(), String>> {
        let (token, task) = split_mention(&self.composer.draft)?;
        let target = self.delegate_mention_target(token)?;
        if self.delegation_path_collision(token)
            || (self.remote_selected.is_some() && self.indexed_mention_path_exists(token))
        {
            return None;
        }
        if !self.composer.attachments.is_empty() {
            return Some(Err("添付ファイルを外してから、子スレッドに任せてください".into()));
        }
        let parent = match self.delegation_parent() {
            Ok(parent) => parent,
            Err(error) => return Some(Err(error)),
        };
        let key = parent.key.clone();
        let draft = self.composer.draft.clone();
        let token = token.to_owned();
        let reply = self.composer.reply.clone();
        let mut quoted_task = self.composer.reply_quote();
        quoted_task.push_str(task);
        if let Err(error) = self.composer.take_sent() {
            return Some(Err(error));
        }
        self.reset_composer_input();
        self.persist_thread_drafts();
        let draft = DelegationDraft::Taken {
            text: draft,
            reply,
            revision: self.composer.draft_revision,
            attachment_epoch: self.composer.attachment_epoch,
        };
        let result = self.route_mention_delegation(parent, target, token, quoted_task, draft.clone(), open_new);
        if result.is_err() {
            draft.restore_on_failure(self, &key);
        }
        Some(result)
    }

    fn route_mention_delegation(
        &mut self,
        parent: Parent,
        target: Target,
        token: String,
        task: String,
        draft: DelegationDraft,
        open_new: bool,
    ) -> Result<(), String> {
        let at = target.destination.clone();
        let same_location = parent.remote == at.remote && parent.location == at.location;
        if same_location && parent.remote_agent.is_none() {
            if let Some(cwd) = parent.cwd().map(Path::to_owned) {
                return self.launch_delegation(parent, target, cwd, task, None, Some(draft), None, open_new);
            }
        }
        let known = self.folder_candidates(&at);
        let remote = self.delegation_remote(&at)?;
        let revision = self.selection_revision;
        let key = parent.key.clone();
        self.background_transfer(
            "delegate.mention",
            move || {
                let mut parent = parent;
                if let Some(source) = &parent.remote_agent {
                    let listing = source.project_files(
                        &parent.thread,
                        &[String::new(), token.clone()],
                        false,
                        true,
                    )?;
                    if parent.cwd().is_none() && !listing.root.is_empty() {
                        parent.session.cwd = Some(listing.root.into());
                    }
                    let mut listings = listing.listings.into_iter();
                    let rows = listings
                        .next()
                        .ok_or("親の作業フォルダを確認できませんでした")??;
                    if rows.iter().any(|row| row.path.eq_ignore_ascii_case(&token))
                        || listings.next().is_some_and(|rows| rows.is_ok())
                    {
                        return Ok((parent, None));
                    }
                }
                let direct = same_location.then(|| parent.cwd().map(Path::to_owned)).flatten();
                let resolved = if let Some(cwd) = direct {
                    (Some(cwd), Vec::new(), None)
                } else {
                    let (folders, error) = load_folders(remote.as_ref(), &at, known);
                    let matched = error
                        .is_none()
                        .then(|| parent.cwd().and_then(|cwd| same_folder(&folders, cwd)))
                        .flatten();
                    (matched.map(PathBuf::from), folders, error)
                };
                Ok((parent, Some(resolved)))
            },
            move |root, resolved: Result<_, String>| {
                let selected = root.selection_revision == revision
                    && root.displayed_key().as_ref() == Some(&key);
                let backup = draft.clone();
                let result = match resolved {
                    Err(error) => Err(error),
                    Ok((parent, Some((Some(cwd), _, _)))) => {
                        root.launch_delegation(parent, target, cwd, task, None, Some(draft), None, open_new)
                    }
                    Ok((parent, Some((None, folders, error)))) if selected => {
                        root.show_delegate_dialog(parent, target, task, Some(draft), Some(folders), open_new)
                            .map(|()| root.delegate_dialog.as_mut().unwrap().error = error)
                    }
                    Ok((_, None)) if selected => {
                        if draft.restore_on_failure(root, &key) {
                            root.send_remote(open_new)
                        } else {
                            Ok(())
                        }
                    }
                    Ok(_) => {
                        draft.restore_on_failure(root, &key);
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    backup.restore_on_failure(root, &key);
                    return root.thread_failed(Some(key), error);
                }
                Ok(())
            },
        )
    }
}

fn insert_token(tokens: &mut BTreeMap<String, Option<Target>>, name: String, target: Target) {
    tokens
        .entry(name)
        .and_modify(|existing| {
            if existing.as_ref().is_some_and(|old| {
                old.destination != target.destination
                    || old.provider != target.provider
                    || old.model != target.model
            }) {
                *existing = None;
            }
        })
        .or_insert(Some(target));
}
