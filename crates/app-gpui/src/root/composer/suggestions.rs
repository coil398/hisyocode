use super::*;

impl RootView {
    fn last_assistant_text(&self) -> Option<String> {
        let session = self.list.selected_session()?;
        for turn in session.turns.iter().rev() {
            for item in turn.items.iter().rev() {
                if let TurnItem::AssistantMessage { text } = item {
                    if !text.trim().is_empty() {
                        return Some(text.clone());
                    }
                }
            }
        }
        None
    }

    pub fn refresh_suggestions(&mut self) {
        let enabled = self.resolved_features().suggest_prompts;
        self.update_suggestions(enabled);
    }

    fn update_suggestions(&mut self, enabled: bool) {
        if !enabled {
            self.suggestions.clear();
            return;
        }
        self.suggestions = self
            .last_assistant_text()
            .map(|text| hisyocode_core::prompt_suggest::from_text(&text))
            .unwrap_or_default();
    }

    pub(in crate::root) fn use_suggestion(&mut self) -> Result<(), String> {
        self.refresh_suggestions();
        let index = match self.palette_query().parse::<usize>() {
            Ok(value) if value > 0 => value - 1,
            _ => 0,
        };
        let text = self
            .suggestions
            .get(index)
            .cloned()
            .ok_or_else(|| "提案がありません".to_string())?;
        self.insert_chip(&text);
        self.palette.close();
        Ok(())
    }

    pub(crate) fn suggestion_keys_active(&self) -> bool {
        self.slash_keys_active() && !self.new_thread.open && !self.is_composing()
            && !self.displaying_hermes()
            && self.composer.draft.is_empty() && !self.suggestions.is_empty()
            && self.completion_items().is_empty()
    }

    pub(crate) fn apply_next_suggestion(&mut self) -> bool {
        if !self.suggestion_keys_active() {
            return false;
        }
        let text = self.suggestions[0].clone();
        let len = text.len();
        self.commit_input(InputField::Composer, text, len);
        true
    }
}
