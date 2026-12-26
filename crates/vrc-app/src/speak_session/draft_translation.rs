//! Manual-edit debounced preview translation and send-time concurrent multi-language translation.

use super::*;

/// Debounce delay after manual typing stops before triggering live re-translation preview.
const MANUAL_EDIT_TRANSLATE_DEBOUNCE: Duration = Duration::from_millis(600);

impl SpeakSessionManager {
    pub(super) fn is_desktop_manual_edit_active(&self) -> bool {
        self.manual_edit_mode && !self.auto_send
    }

    pub(super) fn clear_manual_draft_state(&mut self) {
        self.manual_draft_text.clear();
        self.manual_cached_orig.clear();
        self.manual_cached_translations.clear();
        self.manual_translation_dirty = false;
        self.manual_latest_translate_job_id = None;
        self.manual_translate_deadline = None;
        self.manual_active_partials.clear();
    }

    pub(super) fn cancel_in_flight_preview_translations(&mut self) {
        for (_, cancel_tx) in self.translate_cancels.drain(..) {
            let _ = cancel_tx.send(true);
        }
        self.preview_job_targets.clear();
        self.manual_latest_translate_job_id = None;
    }

    fn ordered_manual_cached_translations(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for code in self.translate_targets.enabled_codes() {
            if let Some((_, text)) = self
                .manual_cached_translations
                .iter()
                .find(|(c, _)| *c == code)
            {
                let t = text.trim();
                if !t.is_empty() {
                    out.push((code, t.to_string()));
                }
            }
        }
        out
    }

    fn manual_cached_covers_all_targets(&self, orig_trimmed: &str) -> bool {
        if self.manual_translation_dirty || self.manual_cached_orig != orig_trimmed {
            return false;
        }
        self.translate_targets.enabled_codes().iter().all(|code| {
            self.manual_cached_translations
                .iter()
                .any(|(c, t)| c == code && !t.trim().is_empty())
        })
    }

    fn compute_manual_char_count(&self, translation_text: &str) -> usize {
        if self.is_translation_only_active() {
            translation_text.chars().count()
        } else if !translation_text.is_empty() && !self.manual_draft_text.is_empty() {
            translation_text.chars().count() + 1 + self.manual_draft_text.chars().count()
        } else if !translation_text.is_empty() {
            translation_text.chars().count()
        } else {
            self.manual_draft_text.chars().count()
        }
    }

    pub(super) fn current_manual_hint(&self) -> String {
        if !self.translate_targets.any() || self.manual_draft_text.trim().is_empty() {
            return String::new();
        }
        if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            return "已开启「仅在发送时翻译」，发送时将自动翻译".to_string();
        }
        if self.manual_latest_translate_job_id.is_some() {
            return "正在翻译...".to_string();
        }
        if self.manual_translate_deadline.is_some() {
            return "停手后将自动重译...".to_string();
        }
        if self.translation_failed {
            return self.translation_failed_status_text().to_string();
        }
        String::new()
    }

    pub(super) fn emit_manual_translation_preview(&self, hint: String) {
        let ordered = self.ordered_manual_cached_translations();
        let trans_u = ChatboxUtterance::new("", &ordered);
        let translation_text = format_grouped_translations_only(std::slice::from_ref(&trans_u));
        let char_count = self.compute_manual_char_count(&translation_text);
        let _ = self.ui_tx.send(SpeakUiUpdate::ManualTranslationPreview {
            generation: self.generation,
            translation_text,
            hint,
            char_count,
        });
    }

    pub(super) fn handle_set_manual_edit_mode(
        &mut self,
        enabled: bool,
        translate_mode: DesktopEditTranslateMode,
    ) {
        let prev_mode = self.edit_translate_mode;
        if self.manual_edit_mode != enabled {
            self.cancel_in_flight_preview_translations();
        }
        self.manual_edit_mode = enabled;
        self.edit_translate_mode = translate_mode;
        info!(
            manual_edit_mode = enabled,
            ?translate_mode,
            "Updated desktop Speak manual edit mode"
        );
        if !enabled {
            self.clear_manual_draft_state();
            return;
        }
        if !self.is_desktop_manual_edit_active() {
            return;
        }
        if prev_mode != translate_mode
            && self.translate_targets.any()
            && !self.manual_draft_text.trim().is_empty()
        {
            match translate_mode {
                DesktopEditTranslateMode::OnSendOnly => {
                    self.manual_translate_deadline = None;
                    self.cancel_in_flight_preview_translations();
                    self.manual_cached_translations.clear();
                    self.manual_translation_dirty = true;
                    self.emit_manual_translation_preview(
                        "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
                    );
                }
                DesktopEditTranslateMode::AutoDebounce => {
                    self.manual_translation_dirty = true;
                    self.trigger_manual_draft_translation_preview();
                }
            }
        }
    }

    pub(super) fn handle_sync_manual_draft(
        &mut self,
        text: String,
        translate_now: bool,
        translate_debounced: bool,
    ) {
        if self.manual_draft_text.trim() != text.trim() {
            self.cancel_in_flight_preview_translations();
            self.manual_translate_deadline = None;
        }
        self.manual_draft_text = text;
        let trimmed = self.manual_draft_text.trim().to_string();

        if self.limit_reached
            && (self.is_translation_only_active()
                || self.manual_draft_text.chars().count() < self.max_chars)
        {
            self.limit_reached = false;
            if self.listening && self.mic.is_some() && !self.fatal_error_latched {
                self.emit_status("待命", 0, false);
            }
        }

        if !self.is_desktop_manual_edit_active() {
            return;
        }

        if !self.translate_targets.any() || trimmed.is_empty() {
            self.manual_translate_deadline = None;
            self.cancel_in_flight_preview_translations();
            self.manual_cached_orig.clear();
            self.manual_cached_translations.clear();
            self.manual_translation_dirty = false;
            if self.translation_failed {
                self.translation_failed = false;
                self.translation_error_detail = None;
                if self.listening
                    && self.mic.is_some()
                    && !self.fatal_error_latched
                    && !self.speech_open
                {
                    self.emit_status("待命", 0, false);
                }
            }
            self.emit_manual_translation_preview(String::new());
            return;
        }

        if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
            self.manual_translate_deadline = None;
            self.cancel_in_flight_preview_translations();
            self.manual_cached_translations.clear();
            self.manual_translation_dirty = true;
            // Preserve the failure banner when restoring a failed retry draft (`!translate_now && !translate_debounced`).
            if translate_now || translate_debounced || !self.translation_failed {
                self.emit_manual_translation_preview(
                    "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
                );
            }
            return;
        }

        if self.manual_cached_covers_all_targets(&trimmed) {
            self.manual_translate_deadline = None;
            self.emit_manual_translation_preview(String::new());
            return;
        }

        self.manual_translation_dirty = true;
        if translate_now {
            self.manual_translate_deadline = None;
            self.trigger_manual_draft_translation_preview();
        } else if translate_debounced {
            self.cancel_in_flight_preview_translations();
            self.manual_translate_deadline = Some(Instant::now() + MANUAL_EDIT_TRANSLATE_DEBOUNCE);
            self.emit_manual_translation_preview("停手后将自动重译...".to_string());
        }
    }

    pub(super) fn handle_set_manual_limit_reached(&mut self, reached: bool) {
        if reached {
            if self.limit_reached {
                return;
            }
            self.limit_reached = true;
            self.advance_generation_and_hard_cancel(false);
            self.flush_usage_to_disk(false);
            self.emit_status("字数已满", 2, false);
            info!(
                max_chars = self.max_chars,
                "Desktop manual draft hit character cap during voice input; paused recognition"
            );
        } else if self.limit_reached {
            self.limit_reached = false;
            if self.listening && self.mic.is_some() && !self.fatal_error_latched {
                self.emit_status("待命", 0, false);
            }
            info!("Desktop manual draft dropped below character cap; resumed recognition");
        }
    }

    pub(super) fn trigger_manual_draft_translation_preview(&mut self) {
        if !self.is_desktop_manual_edit_active()
            || !self.translate_targets.any()
            || self.edit_translate_mode != DesktopEditTranslateMode::AutoDebounce
        {
            return;
        }
        let orig = self.manual_draft_text.trim().to_string();
        if orig.is_empty() {
            return;
        }
        if self.translator.is_none() {
            self.record_translation_error(
                Some("未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string()),
                true,
            );
            return;
        }
        self.cancel_in_flight_preview_translations();
        let job_id = self.alloc_translate_job_id();
        self.manual_latest_translate_job_id = Some(job_id);
        let codes = self.translate_targets.enabled_codes();
        self.emit_manual_translation_preview("正在翻译...".to_string());
        self.spawn_translation_job(job_id, orig, codes, false);
    }

    pub(super) fn update_translation_policy(&mut self) {
        let was_only = self.is_translation_only_active();
        self.translate_targets = SpeakTranslateTargets::from_config(&self.speak_cfg);
        self.send_translation_only = self.speak_cfg.send_translation_only;
        if !was_only && self.is_translation_only_active() {
            self.outbox.require_translations();
        }
    }

    pub(super) fn emit_transcript(&self) {
        let translation_only = self.is_translation_only_active();
        let (text, translation_text, original_text) = if self.preview_utterances.is_empty() {
            let mut raw = self.transcript.full_text();
            if self.limit_reached && !translation_only {
                raw = truncate_chars(&raw, self.max_chars);
            }
            (raw.clone(), String::new(), raw)
        } else {
            let (joined, agg) = compose_manual_preview_utterance(
                &self.preview_utterances,
                &self.transcript.full_text(),
                self.translate_targets,
                self.max_chars,
                translation_only,
            );
            let trans = format_grouped_translations_only(std::slice::from_ref(&agg));
            let orig = format_grouped_orig_only(std::slice::from_ref(&agg));
            (joined, trans, orig)
        };
        let char_count = if translation_only {
            translation_text.chars().count()
        } else {
            text.chars().count()
        };
        let _ = self.ui_tx.send(SpeakUiUpdate::Transcript {
            generation: self.generation,
            text,
            translation_text,
            original_text,
            char_count,
        });
    }

    fn translation_error(&mut self, detail: Option<String>) {
        self.record_translation_error(detail, true);
    }

    fn record_translation_error(&mut self, detail: Option<String>, update_preview: bool) {
        self.translation_failed = true;
        let status_text = self.translation_failed_status_text();
        let detail = detail
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "文本翻译失败，请检查模型配置或网络状态".to_string());
        self.translation_error_detail = Some(detail.clone());
        if update_preview {
            if self.is_desktop_manual_edit_active() {
                self.emit_manual_translation_preview(status_text.to_string());
            } else {
                self.emit_transcript();
            }
        }
        self.emit_status_with_detail(status_text, 3, self.speech_open, detail);
    }

    fn restore_failed_group(
        &mut self,
        job_id: u64,
        group: Vec<ChatboxUtterance>,
        error_detail: Option<String>,
    ) {
        if self.is_desktop_manual_edit_active() {
            // The editor has optimistically cleared the confirmed snapshot. Never replace
            // a newer draft with this older one; the controller waits for an empty editor.
            let _ = self.ui_tx.send(SpeakUiUpdate::RetryManualDraft {
                job_id,
                text: format_grouped_orig_only(&group),
            });
        } else {
            // Do not put failures in the STT buffer: a later auto-final drains it.
            let index = self.preview_utterances.partition_point(|u| u.id < job_id);
            self.preview_utterances.splice(
                index..index,
                group
                    .into_iter()
                    .enumerate()
                    .map(|(offset, item)| PreviewUtterance {
                        id: job_id + offset as u64,
                        orig: item.orig,
                        translations: item.translations,
                    }),
            );
        }
        self.translation_error(error_detail);
    }

    pub(super) fn finish_send(
        &mut self,
        job: Option<u64>,
        orig: &str,
        translations: &[(&'static str, String)],
    ) -> bool {
        self.finish_group(job, vec![ChatboxUtterance::new(orig, translations)], None)
    }

    fn finish_group(
        &mut self,
        job: Option<u64>,
        group: Vec<ChatboxUtterance>,
        error_detail: Option<String>,
    ) -> bool {
        let mut text = aggregate_draft(&group);
        // A later settings change must never relax privacy for an in-flight confirmation.
        if self.is_translation_only_active()
            || job.and_then(|id| self.outbox.translation_only(id)) == Some(true)
        {
            text.translations = chatbox::completed_translations(&group, self.max_chars);
            if text.translations.is_empty() {
                self.outbox.finish(job, None);
                let id = job.unwrap_or_else(|| self.alloc_translate_job_id());
                self.restore_failed_group(id, group, error_detail);
                return false;
            }
            text.orig.clear();
        }
        self.outbox.finish(job, Some(text));
        true
    }

    pub(super) fn handle_send_manual_draft(&mut self, text: String) {
        let snapshot = text.trim();
        if snapshot.is_empty() {
            return;
        }
        // The final edit/IME commit may not have reached SyncManualDraft yet.
        let cached = if self.manual_cached_covers_all_targets(snapshot) {
            self.ordered_manual_cached_translations()
        } else {
            Vec::new()
        };
        self.confirm_group(vec![ChatboxUtterance::new(snapshot, &cached)]);
    }

    pub(super) fn handle_send_text(&mut self, text: String) {
        let snapshot = text.trim();
        if snapshot.is_empty() || !self.listening {
            return;
        }
        let tail = self.transcript.full_text();
        let only = self.is_translation_only_active();
        if self.preview_utterances.is_empty() {
            // In auto mode a final may have consumed the displayed partial before the click.
            if self.auto_send && tail.trim() != snapshot && !self.limit_reached {
                self.emit_transcript();
                return;
            }
            let source = if self.limit_reached && truncate_chars(&tail, self.max_chars) == snapshot
            {
                &tail
            } else {
                snapshot
            };
            self.confirm_group(vec![ChatboxUtterance::new(source, &[])]);
            return;
        }
        // A rendered preview may contain translations. Never translate it as source text.
        let group = visible_draft(
            &self.preview_utterances,
            &tail,
            self.translate_targets,
            self.max_chars,
            only,
        );
        let (rendered, _) = compose_manual_preview_utterance(
            &self.preview_utterances,
            &tail,
            self.translate_targets,
            self.max_chars,
            only,
        );
        if snapshot != rendered && snapshot != format_grouped_orig_only(&group) {
            self.emit_transcript();
            return;
        }
        self.confirm_group(group);
    }

    fn confirm_group(&mut self, group: Vec<ChatboxUtterance>) {
        let only = self.is_translation_only_active();
        let targets = self.translate_targets;
        // Translate whenever any sentence in the group is missing any enabled target language.
        let translate = targets.any()
            && group.iter().any(|u| !u.missing_codes(targets).is_empty());
        if translate && only && self.translator.is_none() && !self.is_desktop_manual_edit_active() {
            self.translation_error(Some(
                "未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string(),
            ));
            return;
        }
        self.advance_generation_and_hard_cancel(true);
        self.flush_usage_to_disk(false);
        if translate {
            let job_id = self.alloc_translate_job_id();
            // Each sentence needs a distinct preview ID if this confirmation fails.
            self.next_translate_job_id += group.len().saturating_sub(1) as u64;
            self.spawn_translation_batch(
                job_id,
                group,
                self.translate_targets.enabled_codes(),
                true,
            );
        } else {
            self.finish_group(None, group, None);
            self.emit_status("待命", 0, false);
        }
    }

    pub(super) fn handle_set_translate_targets(&mut self, targets: SpeakTranslateTargets) {
        self.speak_cfg.translate_en = targets.en;
        self.speak_cfg.translate_ja = targets.ja;
        self.speak_cfg.translate_ko = targets.ko;
        self.update_translation_policy();
        if !targets.any() && self.translation_failed {
            self.translation_failed = false;
            self.translation_error_detail = None;
            if self.listening
                && self.mic.is_some()
                && !self.fatal_error_latched
                && !self.speech_open
            {
                self.emit_status("待命", 0, false);
            }
        }
        info!(
            en = targets.en,
            ja = targets.ja,
            ko = targets.ko,
            "Updated Speak HUD translation target languages"
        );

        if self.is_desktop_manual_edit_active() {
            self.manual_translation_dirty = true;
            if !targets.any() || self.manual_draft_text.trim().is_empty() {
                self.manual_translate_deadline = None;
                self.cancel_in_flight_preview_translations();
                self.manual_cached_translations.clear();
                self.emit_manual_translation_preview(String::new());
            } else if self.edit_translate_mode == DesktopEditTranslateMode::OnSendOnly {
                self.manual_translate_deadline = None;
                self.cancel_in_flight_preview_translations();
                self.manual_cached_translations.clear();
                self.emit_manual_translation_preview(
                    "已开启「仅在发送时翻译」，发送时将自动翻译".to_string(),
                );
            } else {
                self.manual_translate_deadline = None;
                self.trigger_manual_draft_translation_preview();
            }
            return;
        }

        if targets.any() && !self.auto_send {
            // Promote any committed raw Chinese text into `preview_utterances` so it can be translated.
            let committed = self.transcript.take_committed_text();
            let trimmed = committed.trim();
            if !trimmed.is_empty() {
                let id = self.alloc_translate_job_id();
                self.preview_utterances.push(PreviewUtterance {
                    id,
                    orig: trimmed.to_string(),
                    translations: Vec::new(),
                });
            }

            let pending_jobs: Vec<(u64, String, Vec<&'static str>)> = self
                .preview_utterances
                .iter()
                .filter_map(|u| {
                    let missing = u.missing_codes(targets);
                    if missing.is_empty() {
                        None
                    } else {
                        Some((u.id, u.orig.clone(), missing))
                    }
                })
                .collect();

            for (utterance_id, orig, missing) in pending_jobs {
                // Allocate a fresh unique `job_id` per spawned task so rapidly toggling multiple
                // languages on the same preview utterance never shares a `job_id` in
                // `translate_cancels`.
                let job_id = self.alloc_translate_job_id();
                self.preview_job_targets.insert(job_id, utterance_id);
                self.spawn_translation_job(job_id, orig, missing, false);
            }
        }

        self.emit_transcript();
    }

    pub(super) fn alloc_translate_job_id(&mut self) -> u64 {
        let id = self.next_translate_job_id;
        self.next_translate_job_id = self.next_translate_job_id.saturating_add(1);
        id
    }

    fn spawn_translation_job(
        &mut self,
        job_id: u64,
        orig: String,
        lang_codes: Vec<&'static str>,
        confirmed: bool,
    ) {
        self.spawn_translation_batch(
            job_id,
            vec![ChatboxUtterance::new(&orig, &[])],
            lang_codes,
            confirmed,
        );
    }

    fn spawn_translation_batch(
        &mut self,
        job_id: u64,
        mut group: Vec<ChatboxUtterance>,
        lang_codes: Vec<&'static str>,
        confirmed: bool,
    ) {
        let Some(translator) = self.translator.clone().filter(|_| !lang_codes.is_empty()) else {
            warn!("Speak translation unavailable");
            let missing_detail =
                Some("未配置可用翻译模型或 API Key，请前往「设置 -> 模型设置」检查".to_string());
            if confirmed {
                if self.is_translation_only_active() {
                    self.restore_failed_group(job_id, group, missing_detail);
                } else {
                    self.finish_group(None, group, None);
                    self.record_translation_error(missing_detail, false);
                }
            } else {
                self.translation_error(missing_detail);
            }
            return;
        };

        let generation = self.generation;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        if confirmed {
            self.outbox
                .reserve(job_id, self.is_translation_only_active(), cancel_tx);
        } else {
            self.translate_cancels.push((job_id, cancel_tx));
        }

        if !self.speech_open && !self.fatal_error_latched && !self.limit_reached {
            self.emit_status("翻译中", 1, false);
        }

        let tx = self.translate_tx.clone();
        let model_name = translator.model().to_string();

        tokio::spawn(async move {
            let mut usage_list: Vec<(String, SttTokenUsage)> = Vec::new();
            let mut last_error: Option<String> = None;
            // Preserve cached translations and sentence order. Translate only target
            // languages missing on each sentence so newly enabled languages are filled
            // without wasting tokens re-translating already cached ones.
            for item in group.iter_mut() {
                let missing: Vec<&'static str> = lang_codes
                    .iter()
                    .copied()
                    .filter(|code| {
                        !item
                            .translations
                            .iter()
                            .any(|(c, t)| c == code && !t.trim().is_empty())
                    })
                    .collect();
                if missing.is_empty() {
                    continue;
                }
                let had_translations = !item.translations.is_empty();
                let mut join_set = tokio::task::JoinSet::new();
                for code in missing {
                    let tr = translator.clone();
                    let src = item.orig.clone();
                    let cancel = cancel_rx.clone();
                    join_set.spawn(async move {
                        let res = tr
                            .translate_streaming_to(code, &src, &[], cancel, |_| {})
                            .await;
                        (code, res)
                    });
                }
                let mut added = false;
                while let Some(joined) = join_set.join_next().await {
                    match joined {
                        Ok((code, Ok(res))) => {
                            if !res.usage.is_empty() {
                                usage_list.push((model_name.clone(), res.usage));
                            }
                            if !res.translated_text.trim().is_empty() {
                                item.translations.push((code, res.translated_text));
                                added = true;
                            }
                        }
                        Ok((_, Err(vrc_speech::SpeechError::Cancelled))) => {}
                        Ok((code, Err(err))) => {
                            warn!(job_id, code, %err, "Speak translation failed for target language");
                            last_error = Some(err.hud_error_detail());
                        }
                        Err(err) => {
                            warn!(job_id, %err, "Speak translation task panicked/cancelled");
                            last_error = Some(format_hud_error_detail(&format!(
                                "翻译任务异常：{err}"
                            )));
                        }
                    }
                }
                if (!had_translations && !added) || *cancel_rx.borrow() {
                    break;
                }
            }

            let _ = tx.send(SpeakTranslateOutcome {
                generation,
                job_id,
                group,
                usage: usage_list,
                confirmed,
                last_error,
            });
        });
    }

    pub(super) fn handle_translate_outcome(&mut self, outcome: SpeakTranslateOutcome) {
        self.translate_cancels
            .retain(|(jid, _)| *jid != outcome.job_id);

        for (model, usage) in outcome.usage {
            self.record_token_usage_for_model(usage, &model);
        }

        // A confirmed send survives manual STT resets, but not an explicit queue reset.
        let stale = if outcome.confirmed {
            self.outbox.translation_only(outcome.job_id).is_none()
        } else {
            outcome.generation != self.generation
                || (self.is_desktop_manual_edit_active()
                    && self.manual_latest_translate_job_id != Some(outcome.job_id))
        };
        if stale {
            debug!(
                ev_gen = outcome.generation,
                job_id = outcome.job_id,
                current_gen = self.generation,
                "Dropped stale Speak translation outcome from cancelled generation"
            );
            return;
        }

        if outcome.confirmed {
            let last_error = outcome.last_error.clone();
            if !self.finish_group(Some(outcome.job_id), outcome.group, outcome.last_error) {
                return;
            }
            if let Some(err_detail) = last_error {
                // Even when original text or partial translations were sent to Chatbox,
                // surface the translation failure in the Speak HUD error banner.
                self.record_translation_error(Some(err_detail), false);
                return;
            }
            if self
                .preview_utterances
                .iter()
                .all(|u| !u.ordered_translations(self.translate_targets).is_empty())
            {
                self.translation_failed = false;
                self.translation_error_detail = None;
            }
        } else if self.is_desktop_manual_edit_active() {
            self.manual_latest_translate_job_id = None;
            self.manual_translate_deadline = None;
            let draft = aggregate_draft(&outcome.group);
            self.manual_cached_orig = draft.orig;
            self.manual_cached_translations = draft.translations;
            self.manual_translation_dirty = self.manual_cached_translations.is_empty();
            if outcome.last_error.is_some()
                || (self.manual_translation_dirty && self.is_translation_only_active())
            {
                self.translation_error(outcome.last_error);
                return;
            }
            self.translation_failed = false;
            self.translation_error_detail = None;
            self.emit_manual_translation_preview(String::new());
        } else if let Some(u) = {
            let target_id = self
                .preview_job_targets
                .remove(&outcome.job_id)
                .unwrap_or(outcome.job_id);
            self.preview_utterances
                .iter_mut()
                .find(|u| u.id == target_id)
        } {
            for (code, text) in aggregate_draft(&outcome.group).translations {
                if let Some((_, existing)) = u.translations.iter_mut().find(|(c, _)| *c == code) {
                    *existing = text;
                } else {
                    u.translations.push((code, text));
                }
            }
            if outcome.last_error.is_some()
                || (self.send_translation_only
                    && self.translate_targets.any()
                    && u.ordered_translations(self.translate_targets).is_empty())
            {
                self.translation_error(outcome.last_error);
                return;
            }
            if self
                .preview_utterances
                .iter()
                .all(|u| !u.ordered_translations(self.translate_targets).is_empty())
            {
                self.translation_failed = false;
                self.translation_error_detail = None;
            }
            self.emit_transcript();
        }

        if self.listening
            && !self.speech_open
            && !self.fatal_error_latched
            && !self.limit_reached
            && self.translate_cancels.is_empty()
        {
            self.emit_status("待命", 0, false);
        }
    }

    pub(super) fn auto_send_committed_if_nonempty(&mut self) {
        let ready = self.transcript.take_committed_text();
        let trimmed = ready.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.translate_targets.any() {
            let job_id = self.alloc_translate_job_id();
            let codes = self.translate_targets.enabled_codes();
            self.spawn_translation_job(job_id, trimmed.to_string(), codes, true);
        } else {
            let to_send = truncate_chars(trimmed, self.max_chars);
            self.finish_send(None, &to_send, &[]);
        }
    }

    pub(super) fn commit_manual_with_translation_if_enabled(&mut self) {
        if !self.translate_targets.any() {
            return;
        }
        let ready = self.transcript.take_committed_text();
        let trimmed = ready.trim();
        if trimmed.is_empty() {
            return;
        }
        let job_id = self.alloc_translate_job_id();
        self.preview_utterances.push(PreviewUtterance {
            id: job_id,
            orig: trimmed.to_string(),
            translations: Vec::new(),
        });
        let codes = self.translate_targets.enabled_codes();
        self.spawn_translation_job(job_id, trimmed.to_string(), codes, false);
    }
}
