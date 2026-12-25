//! コマンドパレット。コマンドとスレッド検索を同じ入力で絞る。

use std::{collections::BTreeSet, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use gpui::prelude::*;
use gpui::{ClickEvent, Context, div, px, rgb};
use hisyocode_core::{i18n::{format_error, ui_label}, ui_prefs::UiLanguage};
use hisyocode_core::search::{self, Query, Recents};
use hisyocode_core::session::Session;
use hisyocode_core::threads::{MetaStore, ThreadKey};

use crate::session_list::{self, display_title, RowStatus};
use crate::root::{QueueSendAction, RootView, TextInput, palette_input_field};
use crate::theme::{CONTROL_H, CONTROL_SM_H, SP_1, SP_2, SP_3, TEXT_XS, Theme};
use crate::ui::{self, Icon};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub id: String,
    pub label: String,
    pub command: Option<String>,
    pub thread_key: Option<ThreadKey>,
    status: Option<RowStatus>,
    group: &'static str,
}

#[derive(Default)]
pub struct Palette {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub items: Vec<PaletteItem>,
    pub(crate) threads_only: bool,
    pub(crate) argument: Option<(&'static str, &'static str)>,
    pub(crate) remote_route: Option<crate::root::remote_routes_ui::RouteInput>,
    pub(crate) argument_hint: Option<String>,
    pub(crate) generation: u64,
    pub(crate) job: Option<gpui::Task<()>>,
    pub(crate) search_complete: bool,
    pub(crate) shortcut_focus: Option<&'static str>,
    pub(crate) cancelled: Option<Arc<AtomicBool>>,
    pub(crate) conversation: Option<ThreadKey>,
    pub(crate) queue_send_action: Option<QueueSendAction>,
}

impl Palette {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn begin(&mut self, threads_only: bool) {
        self.close();
        self.open = true;
        self.threads_only = threads_only;
    }

    pub(super) fn refresh_pane_commands(&mut self, lang: UiLanguage, allowed: impl Fn(&str) -> bool) {
        if !self.open || self.search_complete {
            return;
        }
        let query = self.query.trim().to_lowercase();
        let mut items = commands().iter().filter(|(id, _)| allowed(id)).filter_map(|&(id, label)| {
            let translated = ui_label(lang, label);
            let rank = [match_rank(label, &query), match_rank(translated, &query), match_rank(id, &query)]
                .into_iter().flatten().min()?;
            Some((rank, command_item(id, translated, "コマンド", id.into())))
        }).collect::<Vec<_>>();
        items.sort_by_key(|(rank, _)| *rank);
        self.apply(self.generation, items.into_iter().map(|(_, item)| item).collect());
        self.search_complete = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.shortcut_focus = None;
        self.argument = None;
        self.argument_hint = None;
        self.remote_route = None;
        self.threads_only = false;
        self.queue_send_action = None;
        self.conversation = None;
        self.edit_query(String::new());
    }

    pub(crate) fn edit_query(&mut self, query: String) {
        self.query = query;
        self.selected = 0;
        self.invalidate_search();
        if let Some(item) = self.argument_item() {
            self.items.push(item);
        }
    }

    pub(crate) fn invalidate_search(&mut self) {
        self.generation += 1;
        if let Some(cancelled) = self.cancelled.take() {
            cancelled.store(true, Ordering::Relaxed);
        }
        self.job = None;
        self.search_complete = false;
        self.items.clear();
    }

    pub(crate) fn delete_last(&mut self) {
        let mut query = self.query.clone();
        query.pop();
        self.edit_query(query);
    }

    fn argument_item(&self) -> Option<PaletteItem> {
        let (id, _) = self.argument?;
        let label = if id == "remote.routeValue" {
            "保存"
        } else {
            commands().iter().find(|(command, _)| *command == id).map_or(id, |(_, label)| *label)
        };
        let item_id = if self.secret_argument() { id.to_owned() } else {
            format!("{id}:{}", self.query.trim())
        };
        Some(command_item(id, label, "接続", item_id))
    }

    pub(crate) fn apply(&mut self, generation: u64, items: Vec<PaletteItem>) -> bool {
        if !self.open || self.generation != generation || self.argument.is_some() {
            return false;
        }
        let selected = self.selected_item()
            .and_then(|item| items.iter().position(|found| found.id == item.id));
        self.selected = selected.unwrap_or(0);
        self.items = items;
        self.search_complete = true;
        true
    }

    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1).min(self.items.len() - 1);
    }

    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn selected_item(&self) -> Option<&PaletteItem> {
        self.items.get(self.selected)
    }

    pub(crate) fn secret_argument(&self) -> bool {
        self.argument.is_some_and(|(command, _)| command == "deepseek.setApiKey")
    }

    pub(crate) fn element(
        &self,
        input: &TextInput,
        scroll: &gpui::ScrollHandle,
        shortcuts: &std::collections::BTreeMap<String, String>,
        max_height: gpui::Pixels,
        rem: gpui::Pixels,
        error: Option<&str>,
        lang: UiLanguage,
        cx: &mut Context<RootView>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let mut end = SP_1;
        let mut complete = px(0.);
        for (index, item) in self.items.iter().enumerate() {
            if index == 0 || self.items[index - 1].group != item.group {
                end += CONTROL_SM_H.to_pixels(rem);
            }
            end += CONTROL_H.to_pixels(rem);
            if end + SP_1 > max_height {
                break;
            }
            complete = end + SP_1;
        }
        let mut rows = div().id("palette-items").flex().flex_col()
            .min_h_0().overflow_y_scroll().track_scroll(scroll)
            .when(!self.items.is_empty(), |rows| {
                rows.p(SP_1).max_h(if complete > px(0.) { complete } else { max_height })
            });
        let generation = self.generation;
        for (index, item) in self.items.iter().enumerate() {
            let group = item.group;
            // 見出しと先頭行を同じスクロール項目にする。
            let starts_group = index == 0 || self.items[index - 1].group != group;
            let selected = index == self.selected;
            let id = item.id.clone();
            let shortcut = item.command.as_deref().and_then(|id| shortcuts.get(id));
            let label = match (item.command.as_deref(), self.queue_send_action) {
                (Some("queue.sendNow"), Some(action)) => ui_label(lang, action.label()),
                _ => item.label.as_str(),
            };
            rows = rows.child(div().flex_shrink_0()
                .when(starts_group, |section| section.child(
                    div().h(CONTROL_SM_H).px(SP_3).pt(SP_2)
                        .text_size(TEXT_XS).text_color(rgb(theme.fg[1])).child(ui_label(lang, group))))
                .child(ui::menu_row_shell(("palette-option", index), true, theme)
                    .px(SP_3)
                    .when(selected, |row| row.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child(match item.thread_key.is_some().then_some(Icon::MessageSquare)
                        .or_else(|| item.command.as_deref().and_then(command_icon))
                    {
                        Some(glyph) => ui::icon(glyph, crate::theme::SP_4, theme.fg[1]).into_any_element(),
                        None => div().w(crate::theme::SP_4).flex_shrink_0().into_any_element(),
                    })
                    .child(crate::theme::single_line(label.to_owned()).min_w_0().flex_1())
                    .when_some(item.status, |row, status| row.child(session_list::status_badge_label(status, ui_label(lang, status.label()), theme)))
                    .when_some(shortcut, |row, shortcut| row.child(crate::ui::kbd_badge(shortcut.clone(), theme)))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if root.palette.generation == generation && root.palette.open
                            && root.palette.items.get(index).is_some_and(|item| item.id == id)
                        {
                            root.palette.selected = index;
                            root.confirm_palette_click(cx);
                        }
                    }))));
        }
        crate::ui::popover_surface(theme).id("palette-panel")
            .w(crate::theme::PALETTE_W).max_w_full().flex().flex_col().overflow_hidden()
            .child(ui::input_shell("palette-query", true, false, theme)
                .flex().items_center().min_w_0().h(CONTROL_H).mx(SP_1).mt(SP_1).px(SP_2).gap(SP_2)
                .when(self.argument.is_some(), |query| query.mb(SP_1))
                .when(self.argument.is_none(), |query| {
                    query.child(ui::icon(Icon::Search, crate::theme::SP_4, theme.fg[1]).flex_shrink_0())
                })
                .child(palette_input_field(input, &self.query,
                    self.argument_hint.as_deref().unwrap_or_else(|| self.argument.map_or(
                        ui_label(lang, if self.threads_only { "スレッドを検索" } else { "コマンドやスレッドを検索" }),
                        |(_, hint)| ui_label(lang, hint),
                    )), self.secret_argument(), cx))
                .when(!self.query.is_empty(), |query| query.child(
                    crate::ui::icon_close_button("palette-query-clear", ui_label(lang, "検索をクリア"), theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.palette.edit_query(String::new());
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                )))
            .when_some(error.filter(|_| self.argument.is_some()), |panel, error| {
                panel.child(div().px_3().py_1().text_color(rgb(theme.danger)).child(format_error(lang, error)))
            })
            .when(self.argument.is_none(), |panel| panel.child(rows))

    }

}

pub fn commands() -> &'static [(&'static str, &'static str)] {
    &[
        ("thread.new", "新規スレッド"),
        ("agentProject.add", "プロジェクトを追加"),
        ("agentProject.status", "プロジェクトの状況"),
        ("thread.importTerminal", "端末の会話を探して続ける"),
        ("browser.takeover", "ブラウザ操作を引き取る"),
        ("browser.resume", "ブラウザの AI 操作を再開"),
        ("browser.allowOrigin", "許可するサイトを追加"),
        ("settings.open", "設定"),
        ("language.set:ja", "表示言語を日本語にする"),
        ("language.set:en", "表示言語を英語にする"),
        ("app.quit", "完全に終了"),
        ("usage.open", "使用量"),
        ("mcp.add", "MCP サーバーを追加"),
        ("mcp.sharing", "外部アプリをつなぐ（MCP）"),
        ("remote.routes", "接続経路を切り替える"),
        ("palette.searchThreads", "スレッドを検索・移動"),
        ("composer.send", "送信"),
        ("composer.justDo", "確認なしで進めさせる"),
        ("thread.interrupt", "止める"),
        ("thread.stop", "セッションを終了"),
        ("thread.stopChildren", "子スレッドをすべて止める"),
        ("thread.toggleChildControls", "子スレッドの操作を開閉"),
        ("find.open", "スレッド内を検索"),
        ("side.toggle", "サイドセッション"),
        ("side.sendDraft", "サイドセッションで送る"),
        ("side.discard", "サイドセッションの履歴を残さず閉じる"),
        ("detail.info", "スレッド情報"),
        ("remote.link", "他の PC をつなぐ"),
        ("remote.unlink", "他の PC を外す"),
        ("thread.prev", "前のスレッド"),
        ("thread.next", "次のスレッド"),
        ("thread.nextAttention", "次の要対応へ移る"),
        ("sidebar.unreadOnly", "未読だけを表示"),
        ("thread.markAllRead", "すべて既読にする"),
        ("thread.back", "直前に見たスレッドへ戻る"),
        ("thread.forward", "見た順に進む"),
        ("thread.renameInline", "一覧で名前を書き換える"),
        ("sidebar.filter", "一覧を絞り込む"),
        ("sidebar.filterClear", "絞り込みを解除"),
        ("list.sortRecent", "並び順: 最後の発言順"),
        ("list.sortCreated", "並び順: 作成順"),
        ("list.sortManual", "並び順: 手動"),
        ("thread.addLabel", "ラベルを付ける"),
        ("thread.removeLabel", "ラベルを外す"),
        ("thread.pin", "ピン留め"),
        ("thread.unpin", "ピン解除"),
        ("thread.settle", "完了にする"),
        ("thread.settleRange", "選択を完了にする"),
        ("thread.unsettle", "完了を戻す"),
        ("thread.snooze", "スヌーズ"),
        ("thread.wake", "スヌーズ解除"),
        ("thread.archive", "アーカイブ"),
        ("sidebar.openArchive", "アーカイブを開く"),
        ("thread.unarchive", "アーカイブ解除"),
        ("thread.delete", "一覧から削除"),
        ("thread.undo", "操作を取り消す"),
        ("thread.restart", "新しい会話を始める"),
        ("thread.fanoutDialog", "複数の AI にまとめて送る"),
        ("thread.fanoutCompare", "まとめた会話を見比べる"),
        ("thread.fanout", "複数モデルへ送る"),
        ("thread.delegate", "子スレッドに任せる"),
        ("thread.workSplit", hisyocode_core::work_split::TITLE),
        ("composer.editFrom", "ここから編集"),
        ("composer.attachWindow", "ウィンドウを添える"),
        ("appControl.manage", "アプリ操作を管理"),
        ("appControl.takeOver", "操作を引き取る"),
        ("appControl.resume", "AI 操作を再開"),
        ("composer.commitMessage", "コミットメッセージ候補"),
        ("approval.answer", "入力に答える"),
        ("diagnostics.export", "診断ログを書き出す"),
        ("settings.start", "接続サーバーを起動"),
        ("settings.stop", "接続サーバーを停止"),
        ("approval.allow", "今回だけ許可"),
        ("approval.always", "このセッションで許可"),
        ("approval.deny", "拒否"),
        ("terminal.toggle", "ターミナル"),
        ("terminal.fullscreen", "ターミナルを全画面"),
        ("terminal.split", "ターミナルを左右に分割"),
        ("terminal.splitDown", "ターミナルを上下に分割"),
        ("terminal.focusNext", "ターミナルの分割を行き来"),
        ("terminal.search", "ターミナルの出力を検索"),
        ("composer.cyclePermission", "承認方法を切り替え"),
        ("composer.cycleEffort", "思考量を切り替え"),
        ("find.next", "次の一致"),
        ("find.prev", "前の一致"),
        ("composer.stash", "入力を退避"),
        ("composer.restoreStash", "退避した入力を戻す"),
        ("composer.stashes", "退避した下書き一覧"),
        ("composer.cite", "選択中の発言を引用"),
        ("composer.cycleSendMode", "送信方法を切り替え"),
        ("composer.sendAndNew", "送って新規スレッド"),
        ("composer.interruptAndSend", "中断して送る"),
        ("queue.interruptAndSend", "キューを中断して送る"),
        ("list.toggleGroup", "フォルダごとに並べる"),
        ("workspace.toggleGrouping", "ワークスペースでまとめる"),
        ("folder.remove", "フォルダを一覧から消す"),
        ("detail.cycleTools", "会話の表示段階を切り替える"),
        ("detail.modeReplies", "会話を返答中心にする"),
        ("detail.modeThinking", "会話に思考も表示する"),
        ("detail.modeTools", "会話にツール詳細も表示する"),
        ("detail.prevMessage", "前の発言へ"),
        ("detail.nextMessage", "次の発言へ"),
        ("conversation.split", "会話を横に並べて見る"),
        ("conversation.full", "全幅に戻す"),
        ("conversation.window", "別ウィンドウで開く"),
        ("conversation.swap", "左右の会話を入れ替える"),
        ("conversation.focus", "もう一方のペインへ移動"),
        ("thread.copyRef", "スレッド参照をコピー"),
        ("thread.shareGuest", "ゲストリンクを共有"),
        ("thread.copyLink", "会話リンクをコピー"),
        ("link.open", "リンクを開く"),
        ("queue.hold", "キューを保留"),
        ("queue.resume", "キューを再開"),
        ("queue.sendNow", "キューを今すぐ送る"),
        ("queue.remove", "キューの項目を削除"),
        ("queue.moveUp", "キューを上へ"),
        ("queue.moveDown", "キューを下へ"),
        ("queue.edit", "キューの項目を編集"),
        ("queue.applyEdit", "キューの編集を反映"),
        ("settings.toggleTheme", "テーマを切り替え"),
        ("settings.cycleColorTheme", "カラーセットを切り替え"),
        ("settings.cycleTextSize", "文字の大きさを切り替え"),
        ("settings.colorTheme.default", "カラーセット: 標準"),
        ("settings.colorTheme.claude", "カラーセット: Claude"),
        ("settings.colorTheme.codex", "カラーセット: Codex"),
        ("settings.colorTheme.antigravity", "カラーセット: Antigravity"),
        ("settings.colorTheme.grok", "カラーセット: Grok"),
        ("plugins.openSettings", "プラグイン設定"),
        (crate::bundle_settings::COMMAND, "スキルとフックをまとめて入れる"),
        ("plugins.toggleVisible", "プラグインの表示を切り替え"),
        ("plugins.toggleCollapsed", "プラグインを折りたたむ・開く"),
        ("plugins.position.toggle", "プラグインの位置を上・下で切り替え"),
        ("hermes.panel", "Hermes メニューを開く / 閉じる"),
        ("hermes.reconnect", "Hermes を再接続"),
        ("folder.open", "フォルダを開く"),
        ("files.toggle", "ファイル"),
        ("diff.search", "差分の中を検索"),
        ("diff.searchNext", "次の差分検索結果"),
        ("diff.searchPrev", "前の差分検索結果"),
        ("diff.openReview", "差分: AI レビューを開く"),
        ("diff.runReview", "差分: AI レビューを実行"),
        ("diff.modeWorking", "差分: 作業中"),
        ("diff.modeStaged", "差分: ステージ"),
        ("diff.modeUnstaged", "差分: 未ステージ"),
        ("diff.modeTurn", "差分: ターン"),
        ("diff.modeBranch", "差分: ブランチ"),
        ("diff.modeCommit", "差分: コミット"),
        ("diff.openCommit", "差分: コミット欄を開く"),
        ("diff.generateCommit", "差分: AI でコミット文案を作成"),
        ("diff.nextChange", "次の変更"),
        ("diff.previousChange", "前の変更"),
        ("diff.layout", "差分の表示を一列・左右並べで切り替え"),
        ("diff.ignoreWhitespace", "差分の空白無視を切り替え"),
        ("file.open", "ファイルを開く"),
        ("file.close", "ファイルを閉じる"),
        ("file.conversation", "会話に戻る"),
        ("file.nextTab", "次のタブ"),
        ("file.previousTab", "前のタブ"),
        ("models.setPrice", "モデル価格を設定"),
        ("models.clearPrice", "モデル価格を消す"),
        ("models.hide", "モデルを表示から外す"),
        ("models.show", "モデルを再表示"),
        ("repo.clone", "リポジトリを複製"),
        ("repo.init", "リポジトリを新規作成"),
        ("repo.publish", "リモートに送る"),
        ("project.addRepo", "フォルダにリポジトリを足す"),
        ("project.removeRepo", "フォルダからリポジトリを外す"),
        ("project.addExclude", "リポジトリ除外を足す"),
        ("diff.toggle", "差分"),
        ("repos.switch", "リポジトリを切り替え"),
        ("git.createBranch", "新しいブランチ"),
        ("git.worktreeBase", "worktree の起点を指定"),
        ("diff.comment", "差分にコメント"),
        ("diff.insertComments", "差分コメントを入力欄へまとめる"),
        ("diff.sendComments", "差分コメントを AI にまとめて送る"),
        ("diff.clearComments", "差分コメントをすべて消す"),
        ("diff.deleteComment", "差分コメントを消す"),
        ("action.add", "フォルダのアクションを足す"),
        ("action.run", "フォルダのアクションを実行"),
        ("action.stop", "フォルダのアクションを止める"),
        ("action.remove", "フォルダのアクションを消す"),
        ("pr.create", "PR を作る"),
        ("pr.review", "PR をレビュー"),
        ("pr.merge", "PR をマージ"),
        ("pr.stack", "PR のスタックを見る"),
        ("pr.status", "PR の状態を見る"),
        ("pr.ciFix", "PR の失敗チェックを選ぶ"),
        ("pr.logs", "失敗したチェックのログ"),
        ("pr.rerun", "失敗したチェックを再実行"),
        ("pr.watch", "PR を見張る"),
        ("pr.unwatch", "PR の見張りをやめる"),
        ("pr.threads", "レビュー指摘を見る"),
        ("pr.reply", "レビュー指摘に返信"),
        ("pr.resolve", "レビュー指摘を解決"),
        ("thread.retitle", "タイトルを生成し直す"),
        ("thread.rename", "タイトルを書き換える"),
        ("titles.setInstructions", "タイトルの指示文を編集"),
        ("git.toggleKeepDefaultFresh", "既定ブランチを最新に保つ設定を切り替え"),
        ("git.toggleStripAiCoauthor", "マージで AI の共著者行を外す設定を切り替え"),
        ("git.setBranchPrefix", "ブランチ名の接頭辞を編集"),
        ("git.setBranchInstructions", "ブランチ名の付け方を編集"),
        ("git.login", "Git ホストへログイン"),
        ("thread.export", "会話を書き出す"),
        ("thread.exportMessages", "発言だけ書き出す"),
        ("thread.switchProvider", "別の AI に替える"),
        ("thread.fork", "会話をフォーク"),
        ("thread.forkWorktree", "新しい worktree でフォーク"),
        ("thread.forkChoose", "作業場所を選んでフォーク"),
        ("thread.transfer", "作業場所を移す"),
        ("thread.rollback", "会話を巻き戻す"),
        ("thread.rollbackChoose", "前の発言を選んで戻す"),
        ("thread.compact", "会話を圧縮する"),
        ("thread.goalPause", "目標を一時停止"),
        ("thread.goalResume", "目標を再開"),
        ("thread.goalClear", "目標を解除"),
        ("features.toggleAutoCompact", "コンテキスト使用率で自動圧縮を切り替え"),
        ("features.setCompactThreshold", "圧縮を始める使用率を設定"),
        ("settings.resetProject", "このフォルダの上書き設定を戻す"),
        ("thread.mention", "スレッドの参照を入力"),
        ("thread.openTerminal", "端末で会話を続ける"),
        ("thread.addToChat", "入力欄に参照を追加"),
        ("thread.pinUp", "ピンを上へ"),
        ("thread.pinDown", "ピンを下へ"),
        ("thread.neverSettle", "自動完了しない"),
        ("thread.followSettle", "自動完了に戻す"),
        ("thread.snoozeFor", "指定時間スヌーズ"),
        ("features.toggleSuggest", "次の入力の提案を切り替え"),
        ("features.toggleAutoSettle", "自動完了を切り替え"),
        ("features.toggleFinishArchive", "作業が終わったスレッドの自動アーカイブを切り替え"),
        ("features.toggleAutoArchive", "自動アーカイブを切り替え"),
        ("features.setArchiveAfter", "自動アーカイブまでの時間を設定"),
        ("prompt.use", "次の提案を使う"),
        ("issue.list", "Issue 一覧"),
        ("issue.create", "Issue を作る"),
        ("providers.probe", "プロバイダーのバージョンを調べる"),
        ("action.start", "フォルダのアクションを起動したままにする"),
        ("action.setWhen", "アクションのタイミングを設定"),
        ("worktree.archive", "この会話の worktree を保管して片づける"),
        ("worktree.showArchivedDiff", "保管した worktree の変更を見る"),
        ("worktree.restore", "保管した worktree を復元"),
        ("worktree.cleanup", "古い worktree を保管して整理"),
        ("worktree.addInclude", "worktree コピー対象を追加"),
        ("worktree.removeInclude", "worktree コピー対象を削除"),
        ("worktree.openInclude", ".worktreeinclude を開く"),
        ("worktree.openSetupError", "worktree 準備の失敗を開く"),
        ("schedule.open", "定期実行を管理"),
        ("automation.open", "自動化を管理"),
        ("instructions.edit", "指示ファイルを編集"),
        ("hooks.edit", "フックを編集"),
        ("schedule.add", "予定を足す"),
        ("schedule.remove", "予定を消す"),
        ("project.setName", "フォルダの表示名を編集"),
        ("project.setIcon", "フォルダのアイコンを編集"),
        ("project.pin", "フォルダをピン留め"),
        ("project.unpin", "フォルダのピン解除"),
        ("project.archive", "フォルダをアーカイブ"),
        ("project.unarchive", "フォルダのアーカイブ解除"),
        ("keys.bind", "キーを割り当てる"),
        ("keys.unassign", "キーの割り当てを外す"),
        ("keys.reset", "キー割り当てを戻す"),
        ("keys.list", "キー割り当ての一覧"),
        ("storage.prune", "古い記録を消す"),
        ("sidebar.toggle", "サイドバーを折りたたむ"),
        ("service.install", "サーバーを常駐させる"),
        ("service.remove", "サーバーの常駐を解除"),
        ("service.status", "サーバーの常駐状態"),
        ("thread.snoozeUntilReset", "上限リセットまでスヌーズ"),
        ("features.toggleWorking", "実行中の見出しを切り替え"),
        ("features.toggleSendKey", "送信キーを切り替え（Enter / Shift+Enter）"),
        ("side.toggleCarryOver", "サイドセッションの引き継ぎを切り替え"),
        ("detail.cards", "詳細カードを出す"),
        ("preset.save", "プリセットを保存"),
        ("preset.apply", "プリセットを適用"),
        ("preset.list", "プリセット一覧"),
        ("fallback.set", "上限時の予備を設定"),
        ("fallback.list", "上限時の予備一覧"),
        ("folder.recent", "最近のフォルダ"),
        ("thread.pickFolder", "フォルダを選んでください"),
        ("thread.pickFanout", "送信先のモデルを選ぶ"),
        ("defaults.show", "既定を見る"),
        ("defaults.set", "既定を設定"),
        ("composer.citeTerminal", "会話に貼る"),
        ("composer.citePreview", "プレビュー注釈を入れる"),
        ("composer.toggleSteer", "割り込み送信を切り替え"),
        ("composer.toggleAutoCompact", "Claude の自動圧縮を切り替え"),
        ("composer.toggleFast", "速度を切り替え"),
        ("composer.locationPicker", "実行場所を選択"),
        ("composer.permissionPicker", "承認方法を選択"),
        ("plan.toggle", "計画モードを切り替え"),
        ("panel.plan", "計画を開く"),
        ("plan.start", "確定した計画で作業を始める"),
        ("git.branchPicker", "ブランチを選択"),
        ("composer.toggleWysiwyg", "入力欄の書式表示を切り替え"),
        ("thread.resumeAtReset", "リセット後に再開"),
        ("diff.turn", "ターンの差分を見る"),
        ("git.compare", "ブランチを比較"),
        ("file.markSeen", "ファイルを既読にする"),
        ("file.unmarkSeen", "既読を外す"),
        ("review.guide", "レビューを開く"),
        ("provider.login", "プロバイダーへログイン"),
        ("instance.list", "インスタンス一覧"),
        ("acp.add", "ACP の AI を登録"),
        ("acp.remove", "ACP の AI の登録を外す"),
        ("acp.list", "ACP の AI 一覧"),
        ("instance.upsert", "インスタンスを保存"),
        ("instance.remove", "インスタンスを消す"),
        ("file.openEditor", "エディタで開く"),
        ("file.reveal", "ファイルマネージャで表示"),
        ("job.add", "ジョブを作る"),
        ("job.assign", "ジョブを割り当てる"),
        ("job.done", "ジョブを完了にする"),
        ("job.list", "ジョブ一覧"),
        ("usage.byModel", "モデル別の使用量"),
        ("env.show", "環境設定を見る"),
        ("env.set", "環境設定を変更"),
        ("sidebar.widen", "サイドバーを広げる"),
        ("sidebar.narrow", "サイドバーを狭める"),
        ("update.check", "更新を調べる"),
        ("update.install", "更新を入れる"),
        ("thread.pinDrag", "ピンのドラッグを開始"),
        ("thread.pinDrop", "ピンをドロップ"),
        ("voice.conversation", "音声会話"),
        ("voice.toggle", "音声入力の開始・停止"),
        ("voice.download", "音声入力のモデルを取得"),
        ("voice.vocabulary", "音声入力の語彙を設定"),
        ("focus.cycle", "次の操作欄に移動"),
    ]
}

pub(crate) fn argument_prompt(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "browser.allowOrigin" => Some(("browser.allowOrigin", "AI に許可するサイトの URL を入力")),
        "thread.rename" => Some(("thread.rename", "新しいタイトルを入力")),
        "thread.addLabel" => Some(("thread.addLabel", "付けるラベルを入力")),
        "thread.removeLabel" => Some(("thread.removeLabel", "外すラベルを入力")),
        "pr.create" => Some(("pr.create", "PR のタイトルを入力")),
        "git.createBranch" => Some(("git.createBranch", "ブランチ名を入力")),
        "git.worktreeBase" => Some(("git.worktreeBase", "リモートブランチかコミットを入力")),
        "diff.comment" => Some(("diff.comment", "ファイル:行（または開始-終了） コメントを入力")),
        "diff.deleteComment" => Some(("diff.deleteComment", "差分コメントの ID を入力")),
        "link.open" => Some(("link.open", "hisyocode:// のリンクを入力")),
        "remote.link" => Some(("remote.link", "接続先の URL")),
        "remote.unlink" => Some(("remote.unlink", "外す PC の名前を入力")),
        "keys.bind" => Some(("keys.bind", "キーとコマンド ID を空白で区切って Enter")),
        "keys.unassign" => Some(("keys.unassign", "外すキーを入力して Enter")),
        "provider.login" => Some(("provider.login", "プロバイダー名を入力（WSL は wsl:名前 も可）")),
        "thread.snoozeFor" => Some(("thread.snoozeFor", "スヌーズする時間を入力（時間単位）")),
        "thread.addToChat" => Some(("thread.addToChat", "スレッド ID を入力")),
        "thread.pickFanout" => Some(("thread.pickFanout", "送り先を空白かカンマで区切って入力（例 claude:opus, codex）")),
        "models.setPrice" => Some(("models.setPrice", "モデル ID、入力価格、出力価格を空白で区切って入力")),
        "deepseek.add" => Some(("deepseek.add", "接続先の名前を入力")),
        "deepseek.setPrice" => Some(("deepseek.setPrice", "入力と出力の単価を入力（例 0.25, 0.80。空欄で解除）")),
        "deepseek.setBaseUrl" => Some(("deepseek.setBaseUrl", "接続先 URL を入力")),
        "deepseek.setModels" => Some(("deepseek.setModels", "モデル ID をカンマか空白で区切って入力")),
        "deepseek.setApiKey" => Some(("deepseek.setApiKey", "API キーを入力（空欄で削除）")),
        "models.clearPrice" => Some(("models.clearPrice", "モデル ID を入力")),
        "models.hide" => Some(("models.hide", "モデル ID を入力")),
        "models.show" => Some(("models.show", "モデル ID を入力")),
        "repo.clone" => Some(("repo.clone", "Git の URL と、必要なら複製先を入力")),
        "repo.init" => Some(("repo.init", "リポジトリのフォルダを入力")),
        "repo.publish" => Some(("repo.publish", "リモートの URL を入力")),
        "project.addRepo" => Some(("project.addRepo", "リポジトリのパスを入力")),
        "project.removeRepo" => Some(("project.removeRepo", "外すリポジトリのパスを入力")),
        "project.addExclude" => Some(("project.addExclude", "除外するパスを入力")),
        "project.setName" => Some(("project.setName", "フォルダの表示名を入力")),
        "project.setIcon" => Some(("project.setIcon", "アイコンを入力")),
        "action.add" => Some(("action.add", "名前、コマンド、引数を空白で区切って入力")),
        "action.run" => Some(("action.run", "アクションの ID を入力")),
        "action.start" => Some(("action.start", "起動するアクションの ID を入力")),
        "action.stop" => Some(("action.stop", "止めるアクションの ID を入力")),
        "action.remove" => Some(("action.remove", "削除するアクションの ID を入力")),
        "action.setWhen" => Some(("action.setWhen", "アクションの ID とタイミング（settle / terminal / worktree）を入力")),
        "worktree.addInclude" => Some(("worktree.addInclude", "コピー対象のパターンを入力")),
        "worktree.removeInclude" => Some(("worktree.removeInclude", "消すパターンを入力")),
        "schedule.add" => Some(("schedule.add", "アクションの ID と実行間隔（分）を入力")),
        "schedule.remove" => Some(("schedule.remove", "消す予定の ID を入力")),
        "issue.create" => Some(("issue.create", "Issue のタイトルを入力")),
        "pr.reply" => Some(("pr.reply", "指摘番号と返信を入力")),
        "pr.resolve" => Some(("pr.resolve", "解決する指摘番号を入力")),
        "file.markSeen" => Some(("file.markSeen", "既読にするファイルの相対パスを入力")),
        "file.unmarkSeen" => Some(("file.unmarkSeen", "既読を外すファイルの相対パスを入力")),
        "file.open" => Some(("file.open", "開くファイルのパスを入力して Enter")),
        "features.setCompactThreshold" => Some(("features.setCompactThreshold", "自動圧縮を始める使用率（%）を数字で入力して Enter")),
        "features.setArchiveAfter" => Some(("features.setArchiveAfter", "「3日」「12時間」のように入力して Enter（数字だけなら日）")),
        "titles.setInstructions" => Some(("titles.setInstructions", "タイトル生成の指示文を入力")),
        "acp.add" => Some(("acp.add", "copilot / gemini / qwen / pi、または id=... command=... args=... の形で入力")),
        "voice.vocabulary" => Some(("voice.vocabulary", "語彙をカンマ区切りで入力")),
        "acp.remove" => Some(("acp.remove", "登録を外す名前を入力")),
        "git.setBranchPrefix" => Some(("git.setBranchPrefix", "ブランチ名の接頭辞を入力（例 feat/）")),
        "git.setBranchInstructions" => Some(("git.setBranchInstructions", "ブランチ名の付け方を入力")),
        "instance.upsert" => Some(("instance.upsert", "id=... provider=... bin=... の形で入力")),
        "instance.remove" => Some(("instance.remove", "削除するインスタンス ID を入力")),
        "preset.save" => Some(("preset.save", "プリセット名、または 名前=追加の指示 を入力")),
        "preset.apply" => Some(("preset.apply", "プリセット名を入力")),
        "fallback.set" => Some(("fallback.set", "claude accounts=名前,既定 models=モデル,モデル の形で入力")),
        "defaults.set" => Some(("defaults.set", "model=... effort=... の形で入力")),
        "job.add" => Some(("job.add", "タイトルと内容を入力")),
        "job.assign" => Some(("job.assign", "ジョブ ID と担当を入力")),
        "job.done" => Some(("job.done", "完了にするジョブ ID を入力")),
        "env.set" => Some(("env.set", "環境設定のキーと値を入力")),
        _ => None,
    }
}

/// コマンドの種類を表すアイコン。当てはまらないものは付けない。
fn command_icon(command: &str) -> Option<Icon> {
    let id = command.split(':').next().unwrap_or(command);
    Some(match id {
        "agentProject.status" => Icon::Activity,
        "agentProject.add" | "thread.new" | "repo.init" | "project.addRepo" | "action.add" | "composer.sendAndNew" => Icon::Plus,
        "composer.interruptAndSend" | "queue.interruptAndSend" => Icon::Square,
        "thread.importTerminal" => Icon::Terminal,
        "thread.interrupt" | "thread.stop" | "thread.stopChildren" | "action.stop" => Icon::CircleStop,
        "thread.pin" | "thread.unpin" => Icon::Star,
        "thread.archive" | "thread.unarchive" | "thread.export" => Icon::Download,
        "thread.rename" | "thread.retitle" | "titles.setInstructions" => Icon::Pencil,
        "thread.copyRef" | "thread.copyLink" => Icon::Copy,
        "thread.restart" | "hermes.reconnect" => Icon::RefreshCw,
        "palette.searchThreads" => Icon::Search,
        "detail.info" => Icon::Info,
        "composer.attachWindow" => Icon::Image,
        "side.toggle" | "side.sendDraft" => Icon::PanelRight,
        "side.discard" => Icon::X,
        _ => match id.split(['.', ':']).next().unwrap_or(id) {
            "thread" => Icon::MessageSquare,
            "settings" | "defaults" | "models" | "titles" | "keys" | "features" | "preset" | "env" | "instance" | "storage" | "voice" | "provider" | "providers" | "update" => Icon::Settings,
            "composer" | "queue" | "prompt" => Icon::Send,
            "approval" => Icon::ShieldCheck,
            "terminal" => Icon::Terminal,
            "find" => Icon::Search,
            "usage" | "diagnostics" | "job" | "schedule" => Icon::Activity,
            "file" | "files" => Icon::File,
            "folder" | "sidebar" | "list" | "workspace" => Icon::Folder,
            "diff" | "review" => Icon::FileDiff,
            "git" | "pr" | "repo" | "project" | "issue" | "action" => Icon::GitBranch,
            "remote" | "mcp" | "hermes" | "plugins" | "service" => Icon::Globe,
            _ => return None,
        },
    })
}

fn command_item(id: &str, label: &str, group: &'static str, command: String) -> PaletteItem {
    PaletteItem { id: id.into(), label: label.into(), command: Some(command), thread_key: None, status: None, group }
}

const DEFAULT_GROUPS: &[(&str, &[&str])] = &[
    ("スレッド", &["thread.new", "settings.open", "palette.searchThreads", "thread.pin"]),
    ("会話", &["composer.send", "composer.justDo", "thread.interrupt", "find.open", "composer.attachWindow"]),
    ("表示", &["list.toggleGroup", "workspace.toggleGrouping", "detail.cycleTools",
        "detail.modeReplies", "detail.modeThinking", "detail.modeTools", "detail.prevMessage", "detail.nextMessage"]),
    ("接続", &["mcp.add", "mcp.sharing", "remote.link", "remote.unlink", "remote.routes"]),
    ("その他", &["terminal.toggle", "terminal.fullscreen", "terminal.split", "terminal.search", "diagnostics.export"]),
];

pub(super) fn remote_thread_items(root: &RootView, query: &str) -> Vec<PaletteItem> {
    let needle = query.trim().to_lowercase();
    let mut matches = Vec::new();
    for remote in &root.remotes {
        for thread in &remote.panel.threads {
            let key = remote.key(&thread.thread_id);
            if hisyocode_core::threads::is_deleted(root.sidebar.store.threads.get(&key)) {
                continue;
            }
            let title = remote.session(&thread.thread_id).map(|session| root.presented_title(session))
                .or(thread.prompt_title.as_deref()).unwrap_or(&thread.thread_id.0);
            let rank = if needle.is_empty() { Some(0) } else {
                [title, remote.remote.name.as_str(), key.0.as_str()].into_iter()
                    .filter_map(|value| match_rank(value, &needle)).min()
            };
            if let Some(rank) = rank {
                matches.push((rank, PaletteItem {
                    id: format!("thread:{}", key.0),
                    label: format!("{title} · {}", remote.remote.name),
                    command: Some("thread.select".into()),
                    thread_key: Some(key),
                    status: Some(remote.thread_status(&thread.thread_id)),
                    group: "接続先のスレッド",
                }));
            }
        }
    }
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().map(|(_, item)| item).collect()
}

fn match_rank(haystack: &str, needle: &str) -> Option<u8> {
    let haystack = haystack.to_lowercase();
    if haystack == needle { return Some(0); }
    if haystack.starts_with(needle) { return Some(1); }
    if haystack.contains(needle) { return Some(2); }
    let mut chars = haystack.chars();
    needle.chars().filter(|ch| !ch.is_whitespace())
        .all(|ch| chars.any(|candidate| candidate == ch)).then_some(3)
}

#[cfg(test)]
fn collect(query: &str, sessions: &[Session], now_ms: u64, store: Option<&MetaStore>) -> Vec<PaletteItem> {
    collect_with(query, sessions, now_ms, store, |_| None)
}

#[cfg(test)]
pub(crate) fn collect_with(
    query: &str, sessions: &[Session], now_ms: u64, store: Option<&MetaStore>,
    load: impl Fn(&Session) -> Option<Session>,
) -> Vec<PaletteItem> {
    collect_with_unread(query, sessions, now_ms, store, BTreeSet::new(), UiLanguage::Ja, load)
}

pub(crate) fn collect_with_unread_state(query: &str, sessions: &[Session], now_ms: u64,
    store: Option<&MetaStore>, unread: &BTreeSet<ThreadKey>, lang: UiLanguage, load: impl Fn(&Session) -> Option<Session>,
) -> Vec<PaletteItem> {
    collect_with_unread(query, sessions, now_ms, store, unread.clone(), lang, load)
}

fn collect_with_unread(
    query: &str, sessions: &[Session], now_ms: u64, store: Option<&MetaStore>,
    unread_keys: BTreeSet<ThreadKey>,
    lang: UiLanguage,
    load: impl Fn(&Session) -> Option<Session>,
) -> Vec<PaletteItem> {
    let _span = hisyocode_core::dlog::slow("palette.search");
    let needle = query.trim().to_lowercase();
    for (command, label) in [("remote.link", "他の PC をつなぐ"), ("remote.unlink", "他の PC を外す")] {
        for prefix in [command, label, ui_label(lang, label)] {
            if let Some((head, tail)) = query.trim().split_at_checked(prefix.len()) {
                if head.eq_ignore_ascii_case(prefix) && tail.starts_with(char::is_whitespace) {
                    return vec![command_item(command, ui_label(lang, label), "接続", format!("{command}:{}", tail.trim()))];
                }
            }
        }
    }
    let mut items = Vec::new();
    if !needle.is_empty() {
        let mut matches: Vec<_> = commands().iter().filter_map(|&(id, label)| {
            let translated = ui_label(lang, label);
            let rank = [match_rank(label, &needle), match_rank(translated, &needle), match_rank(id, &needle)]
                .into_iter().flatten().min()?;
            if id == "service.install" && hisyocode_core::resident::detect().is_none() {
                return None;
            }
            Some((rank, command_item(id, translated, "コマンド", id.into())))
        }).collect();
        matches.sort_by_key(|(rank, _)| *rank);
        items.extend(matches.into_iter().map(|(_, item)| item));
    }

    use std::collections::{BTreeMap, BTreeSet};
    let sessions_by_key: BTreeMap<_, _> = sessions.iter().map(|session| (ThreadKey::of(session), session))
        .filter(|(key, _)| !hisyocode_core::threads::is_deleted(store.and_then(|store| store.threads.get(key))))
        .collect();
    let visible = sessions_by_key.keys().cloned().collect();
    let launchers = store.into_iter().flat_map(|store| &store.threads)
        .filter_map(|(key, meta)| Some((key.clone(), meta.launched_by.clone()?))).collect();
    let (_, children) = session_list::thread_tree(sessions, &visible, &launchers);
    let own_status = |key: &ThreadKey| session_list::row_status(sessions_by_key[key]);
    let title = |key: &ThreadKey| {
        let session = sessions_by_key[key];
        let meta = store.and_then(|store| store.threads.get(key));
        hisyocode_core::titles::preferred(session, meta).unwrap_or_else(|| display_title(session))
    };
    let thread_item = |status, key: ThreadKey, group| PaletteItem {
        id: format!("thread:{}", key.0),
        label: title(&key).into(),
        command: Some("thread.select".into()),
        thread_key: Some(key),
        status: Some(status),
        group,
    };
    if needle.is_empty() {
        let mut recent: Vec<_> = sessions_by_key.iter().collect();
        recent.sort_by_key(|(_, session)| std::cmp::Reverse(session.updated_at.or(session.started_at)));
        items.extend(recent.into_iter().take(5).map(|(key, _)| {
            thread_item(session_list::rollup_status(key, &children, &own_status), key.clone(), "最近のスレッド")
        }));
        // 検索前はよく使う操作を出す。残りの操作も名前や ID で検索できる。
        for &(group, ids) in DEFAULT_GROUPS {
            items.extend(ids.iter().filter_map(|id| {
                let &(id, label) = commands().iter().find(|(command, _)| command == id)?;
                Some(command_item(id, ui_label(lang, label), group, id.into()))
            }));
        }
    } else {
        let status_filter = match (lang, needle.as_str()) {
            (UiLanguage::Ja, "要対応") => Some("要対応"),
            (UiLanguage::Ja, "実行中") => Some("実行中"),
            (UiLanguage::Ja, "完了") => Some("完了"),
            (UiLanguage::Ja, "未読") => Some("未読"),
            (UiLanguage::En, "needs attention") => Some("要対応"),
            (UiLanguage::En, "running") => Some("実行中"),
            (UiLanguage::En, "completed") => Some("完了"),
            (UiLanguage::En, "unread") => Some("未読"),
            _ => None,
        };
        let results = search::search_in_with(sessions, &Query::parse(query), &Recents::default(), now_ms, store, load);
        let by_id = sessions_by_key.iter().filter(|(key, session)| {
            match_rank(&key.0, &needle).is_some()
                || match_rank(&session.id.0, &needle).is_some()
                || match_rank(title(key), &needle).is_some()
        }).map(|(key, _)| key.clone());
        let by_text = results.metadata.iter().chain(&results.messages)
            .map(|hit| ThreadKey::of(&sessions[hit.session]));
        let by_status = status_filter.into_iter().flat_map(|_| sessions_by_key.keys().cloned());
        let mut seen = BTreeSet::new();
        let mut threads: Vec<_> = by_id.chain(by_text).chain(by_status).filter_map(|key| {
            if !seen.insert(key.clone()) {
                return None;
            }
            if status_filter == Some("未読") && !unread_keys.contains(&key) {
                return None;
            }
            let status = session_list::rollup_status(&key, &children, &own_status);
            if status_filter.is_some_and(|filter| filter != "未読" && status.label() != filter) {
                return None;
            }
            Some((status, key))
        }).collect();
        threads.sort_by_key(|(status, _)| status.priority());
        items.extend(threads.into_iter().map(|(status, key)| thread_item(status, key, "スレッド")));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_settings_commands_prompt_for_values() {
        assert_eq!(argument_prompt("deepseek.setBaseUrl").unwrap().0, "deepseek.setBaseUrl");
        assert_eq!(argument_prompt("deepseek.setModels").unwrap().0, "deepseek.setModels");
        assert_eq!(argument_prompt("deepseek.setApiKey").unwrap().0, "deepseek.setApiKey");
    }
    use hisyocode_core::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
    };

    fn session(id: &str, title: &str, text: &str) -> Session {
        Session {
            id: SessionId(id.to_string()),
            agent: AgentKind::Codex,
            title: Some(title.to_string()),
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: vec![Turn {
                index: 0,
                status: TurnStatus::Completed,
                started_at: None,
                completed_at: None,
                items: vec![TurnItem::UserMessage {
                    text: text.to_string(),
                }],
                usage: None,
                user_message_sends: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                reported_usage: Vec::new(),
                item_times: Default::default(),
                checkpoint: None,
            }],
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: Some(1),
        }
    }

    #[test]
    fn language_translates_palette_commands_and_keeps_thread_titles() {
        for (_, label) in commands() {
            assert!(ui_label(UiLanguage::En, label).is_ascii(), "{label}");
        }
        assert_eq!(ui_label(UiLanguage::En, "MCP サーバーを追加"), "Add MCP server");
        assert_eq!(ui_label(UiLanguage::En, "定期実行を管理"), "Manage schedules");
        assert_eq!(hisyocode_core::i18n::schedule_weekday(UiLanguage::En, hisyocode_core::schedule::Weekday::Sun), "Sun");
        let sessions = [session("conversation", "設定", "message")];
        let items = collect_with_unread_state("設定", &sessions, 0, None, &BTreeSet::new(), UiLanguage::En, |_| None);
        assert!(items.iter().any(|item| item.id == "settings.open" && item.label == "Settings"));
        assert!(items.iter().any(|item| item.thread_key.is_some() && item.label == "設定"));
    }

    #[test]
    fn unread_search_offers_unread_sidebar_filter() {
        let row = session("unread", "未読の会話", "message");
        let other = session("read-other", "既読の会話", "message");
        let key = ThreadKey::of(&row);
        // This set is the in-memory state; no read-state file is written for the test.
        let unread = BTreeSet::from([key.clone()]);
        let items = collect_with_unread_state("未読", &[row, other], 0, None, &unread, UiLanguage::Ja, |_| None);
        assert!(items.iter().any(|item| item.command.as_deref() == Some("sidebar.unreadOnly")));
        assert!(items.iter().any(|item| item.thread_key.as_ref() == Some(&key)));
        assert!(!items.iter().any(|item| item.thread_key.as_ref().is_some_and(|thread| thread.0.contains("read-other"))));
    }

    #[test]
    fn status_search_uses_only_the_current_language_and_keeps_title_matches() {
        let failed_title = session("title-failed", "失敗した作業の記録", "body");
        let failed_key = ThreadKey::of(&failed_title);
        let ja = collect_with_unread_state("失敗", &[failed_title], 0, None, &BTreeSet::new(), UiLanguage::Ja, |_| None);
        assert!(ja.iter().any(|item| item.thread_key.as_ref() == Some(&failed_key)));

        let mut running = session("running", "alpha", "body");
        running.turns[0].status = TurnStatus::Running;
        let mut attention = session("attention", "bravo", "body");
        attention.turns[0].status = TurnStatus::WaitingApproval;
        let completed = session("completed", "charlie", "body");
        let sessions = [running, attention, completed];
        for (query, expected) in [("running", "running"), ("needs attention", "attention"), ("completed", "completed")] {
            let items = collect_with_unread_state(query, &sessions, 0, None, &BTreeSet::new(), UiLanguage::En, |_| None);
            let ids = items.iter().filter_map(|item| item.thread_key.as_ref()).map(|key| key.0.as_str()).collect::<Vec<_>>();
            assert_eq!(ids.len(), 1);
            assert!(ids[0].ends_with(expected), "{query}: {ids:?}");
        }
        let unread = ThreadKey::of(&sessions[2]);
        let items = collect_with_unread_state("unread", &sessions, 0, None, &BTreeSet::from([unread.clone()]), UiLanguage::En, |_| None);
        assert!(items.iter().any(|item| item.thread_key.as_ref() == Some(&unread)));
    }

    #[gpui::test]
    fn pending_palette_query_blocks_enter_and_discards_old_rows(cx: &mut gpui::TestAppContext) {
        use std::time::Duration;
        let clock = cx.executor();
        let view = cx.new(|_| {
            RootView::with_sessions(vec![session("a", "first title", ""), session("b", "second title", "")])
        });
        let old_generation = view.update(cx, |root, cx| {
            root.dispatch("palette.searchThreads").unwrap();
            root.palette.edit_query("first title".into());
            root.refresh_palette_history(cx);
            root.palette.generation
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.palette.edit_query("second title".into());
            root.refresh_palette_history(cx);
            root.handle_key("enter").unwrap();
            assert!(root.palette.open);
            assert!(root.palette.selected_item().is_none());
        });
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            let old = collect("first title", &root.list.sessions, 0, None);
            assert!(!root.palette.apply(old_generation, old));
            assert_eq!(root.palette.selected_item().unwrap().label, "second title");
            root.handle_key("enter").unwrap();
            assert_eq!(root.list.selected_session().unwrap().id.0, "b");
        });
    }

    #[test]
    fn filters_commands_and_threads() {
        let sessions = vec![
            session("a", "fix typo", "please typo"),
            session("b", "review", "look at the change"),
        ];
        let mut palette = Palette::new();
        palette.begin(false);
        assert!(palette.apply(palette.generation, collect("", &sessions, 10, None)));
        assert!(palette.items.iter().any(|item| item.id == "thread.pin"));
        palette.edit_query("ピン留め".into());
        assert!(palette.apply(palette.generation, collect(&palette.query, &sessions, 10, None)));
        assert_eq!(palette.items.len(), 2);
        assert_eq!(palette.items[0].id, "thread.pin");
        assert_eq!(palette.items[1].id, "project.pin");
        palette.edit_query("typo".into());
        assert!(!palette.search_complete);
        assert!(palette.apply(palette.generation, collect(&palette.query, &sessions, 10, None)));
        assert!(palette.search_complete);
        assert!(palette.items.iter().any(|item| item.label == "fix typo"));
        palette.move_down();
        palette.move_down();
        assert!(palette.selected_item().is_some());
        palette.close();
        assert!(!palette.open);
    }
    #[test]
    fn recents_are_capped_and_commands_match_labels_and_ids() {
        let sessions: Vec<_> = (0..7).map(|n| {
            let mut row = session(&n.to_string(), "タイトル", "");
            row.updated_at = Some(n);
            row
        }).collect();
        let items = collect("", &sessions, 10, None);
        let ids: Vec<_> = items.iter().take(7).map(|item| item.id.as_str()).collect();
        assert_eq!(ids, [
            "thread:codex/6", "thread:codex/5", "thread:codex/4", "thread:codex/3", "thread:codex/2",
            "thread.new", "settings.open",
        ]);
        assert_eq!(collect("新スレ", &[], 0, None)[0].id, "thread.new");
        assert_eq!(collect("setop", &[], 0, None)[0].id, "settings.open");
    }

    #[test]
    fn thread_results_sort_and_filter_by_rolled_up_status() {
        let complete = session("done", "関連 完了", "");
        let mut parent = session("parent", "関連 親", "");
        parent.turns[0].status = TurnStatus::Running;
        let mut child = session("child", "質問", "");
        child.parent = Some(parent.id.clone());
        child.pending_approvals.push(hisyocode_core::session::ApprovalRequest {
            call_id: "question".into(),
            kind: hisyocode_core::session::ApprovalKind::UserInput,
            detail: "確認してください".into(),
            requested_at: None,
        });
        let mut running = session("run", "関連 実行", "");
        running.turns[0].status = TurnStatus::Running;
        let sessions = [complete, running, parent, child];
        let statuses = |query| collect(query, &sessions, 10, None).into_iter()
            .filter_map(|item| item.status.map(RowStatus::text)).collect::<Vec<_>>();
        assert_eq!(statuses("関連"), ["要対応 · 質問 1", "実行中", "完了"]);
        assert_eq!(statuses("要対応"), ["要対応 · 質問 1", "要対応 · 質問 1"]);
        assert_eq!(statuses("完了"), ["完了"]);
    }

}
