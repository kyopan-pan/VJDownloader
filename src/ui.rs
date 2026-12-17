use eframe::egui;
use eframe::emath::GuiRounding;

use crate::app::DownloaderApp;
use crate::app::IndexUpdateState;
use crate::cursor::pointing;
use crate::logs::ui as log_ui;
use crate::settings::ui as settings_ui;

const PANEL_MIN_WIDTH: f32 = 120.0;
const DOWNLOAD_PANEL_MAX_RATIO: f32 = 0.5;
// Bot対策でダウンロードが拒否されたときのボタン色。
const BOT_BLOCKED_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 38, 38);
// Bot対策の遅延を示す警告色（進行度バー・枠線）。
const BOT_WARNING_COLOR: egui::Color32 = egui::Color32::from_rgb(250, 204, 21);
// 警告テキスト用の読みやすい黄色。
const BOT_WARNING_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(253, 224, 71);
// 狭いペインでもファイル名を読み取りやすくする一覧専用の文字設定。
const FILE_NAME_FONT_SIZE: f32 = 12.0;
const FILE_NAME_LETTER_SPACING: f32 = -1.0;
// 字間を詰めると空白まで狭まり単語の切れ目が読み取りにくくなるため、空白だけは逆に広げる。
const FILE_NAME_SPACE_LETTER_SPACING: f32 = 1.0;

pub fn render(
    // UI全体の状態とアクションの入口
    app: &mut DownloaderApp,
    // 描画・入力を統括するeguiコンテキスト
    root_ui: &mut egui::Ui,
    // ウィンドウ/フレーム操作に使うハンドル
    frame: &eframe::Frame,
) {
    let ctx = root_ui.ctx().clone();
    settings_ui::render_toolbar(app, &ctx);
    render_index_update_toast(&ctx, app);
    let panel_bg = egui::Color32::from_rgb(15, 23, 42);
    let panel_frame = egui::Frame::NONE
        .fill(panel_bg)
        .inner_margin(egui::Margin::symmetric(16, 16));
    let available_width = root_ui.available_width().max(1.0);
    let max_download_width = (available_width * DOWNLOAD_PANEL_MAX_RATIO).max(1.0);
    let min_download_width = PANEL_MIN_WIDTH.min(max_download_width);
    let saved_total_width = (app.download_panel_width + app.search_panel_width).max(1.0);
    let saved_download_ratio =
        (app.download_panel_width / saved_total_width).clamp(0.0, DOWNLOAD_PANEL_MAX_RATIO);
    let default_download_width =
        (available_width * saved_download_ratio).clamp(min_download_width, max_download_width);

    let download_panel = egui::Panel::left("download_section")
        .resizable(true)
        .default_size(default_download_width)
        .size_range(min_download_width..=max_download_width)
        .frame(panel_frame)
        .show(root_ui, |ui| {
            render_download_section(ui, &ctx, app, frame);
        });

    let search_panel = egui::CentralPanel::default()
        .frame(panel_frame)
        .show(root_ui, |ui| {
            render_search_section(ui, &ctx, app, frame);
        });
    app.download_panel_width = download_panel.response.rect.width().max(1.0);
    app.search_panel_width = search_panel.response.rect.width().max(1.0);

    settings_ui::render_windows(
        &app.settings_ui,
        app.updater.view(),
        app.update_blocker(),
        app.updater.notice.as_deref(),
        &ctx,
    );
    log_ui::render_log_viewport(&app.log_ui, &app.status_logs, &ctx);
}

fn render_index_update_toast(ctx: &egui::Context, app: &mut DownloaderApp) {
    const VISIBLE_FOR: f32 = 3.2;
    let (text, color, progress, is_updating) = match &app.index_update_state {
        IndexUpdateState::Idle => return,
        IndexUpdateState::Updating => (
            "インデックスを更新中…".to_string(),
            egui::Color32::from_rgb(16, 190, 255),
            0.0,
            true,
        ),
        IndexUpdateState::Succeeded(at) => {
            let elapsed = at.elapsed().as_secs_f32();
            if elapsed >= VISIBLE_FOR {
                app.index_update_state = IndexUpdateState::Idle;
                return;
            }
            (
                "インデックスを更新しました".to_string(),
                egui::Color32::from_rgb(52, 211, 153),
                (elapsed / 0.45).clamp(0.0, 1.0),
                false,
            )
        }
        IndexUpdateState::Failed { at, message } => {
            let elapsed = at.elapsed().as_secs_f32();
            if elapsed >= VISIBLE_FOR + 2.0 {
                app.index_update_state = IndexUpdateState::Idle;
                return;
            }
            (
                format!("インデックスの更新に失敗しました: {message}"),
                egui::Color32::from_rgb(248, 113, 113),
                (elapsed / 0.3).clamp(0.0, 1.0),
                false,
            )
        }
    };

    egui::Area::new(egui::Id::unique("index_update_toast"))
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-18.0, 18.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_rgb(24, 32, 48))
                .stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.7)))
                .corner_radius(egui::CornerRadius::same(12))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 5],
                    blur: 14,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(100),
                })
                .inner_margin(egui::Margin::symmetric(14, 11))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if is_updating {
                            ui.add(egui::Spinner::new().size(20.0).color(color));
                        } else {
                            let (rect, _) = ui
                                .allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
                            let center = rect.center();
                            let radius = 9.0 * ease_out_back(progress);
                            ui.painter().circle_stroke(
                                center,
                                radius,
                                egui::Stroke::new(2.0, color),
                            );
                            if matches!(app.index_update_state, IndexUpdateState::Succeeded(_)) {
                                paint_check_mark(ui.painter(), center, color, progress);
                            } else {
                                ui.painter().line_segment(
                                    [
                                        center + egui::vec2(0.0, -4.0),
                                        center + egui::vec2(0.0, 2.0),
                                    ],
                                    egui::Stroke::new(2.0, color),
                                );
                                ui.painter().circle_filled(
                                    center + egui::vec2(0.0, 5.0),
                                    1.2,
                                    color,
                                );
                            }
                        }
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(text)
                                .size(12.5)
                                .strong()
                                .color(egui::Color32::from_rgb(226, 232, 240)),
                        );
                    });
                });
        });
}

fn ease_out_back(value: f32) -> f32 {
    let x = value - 1.0;
    1.0 + 2.70158 * x * x * x + 1.70158 * x * x
}

fn paint_check_mark(
    painter: &egui::Painter,
    center: egui::Pos2,
    color: egui::Color32,
    progress: f32,
) {
    let progress = ((progress - 0.35) / 0.65).clamp(0.0, 1.0);
    let start = center + egui::vec2(-4.5, 0.0);
    let middle = center + egui::vec2(-1.2, 3.5);
    let end = center + egui::vec2(5.0, -3.5);
    let stroke = egui::Stroke::new(2.0, color);
    if progress <= 0.4 {
        painter.line_segment([start, start.lerp(middle, progress / 0.4)], stroke);
    } else {
        painter.line_segment([start, middle], stroke);
        painter.line_segment([middle, middle.lerp(end, (progress - 0.4) / 0.6)], stroke);
    }
}

fn render_download_section(
    // ダウンロード画面の描画先UI
    ui: &mut egui::Ui,
    // 入力状態や再描画を扱うコンテキスト
    ctx: &egui::Context,
    // ダウンロード状態と操作を保持するアプリ状態
    app: &mut DownloaderApp,
    // ネイティブドラッグなどフレーム操作に利用
    frame: &eframe::Frame,
) {
    ui.add_space(6.0);

    let content_margin: i8 = 3;
    let panel_fill = egui::Color32::from_rgb(24, 30, 45);
    let panel_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(36, 44, 62));

    // Bot対策で失敗した直後は、ボタン自体を赤くして状態を明示する。
    let restriction = app
        .bot_guard
        .restriction()
        .map(|restriction| (restriction.label(), restriction.message.clone()));

    egui::Frame::NONE
        .fill(egui::Color32::from_rgb(15, 22, 36))
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(18))
        .inner_margin(egui::Margin::symmetric(content_margin, content_margin))
        .show(ui, |ui| {
            let (label, fill, text_color) = if app.download_in_progress {
                (
                    "Stop",
                    egui::Color32::from_rgb(248, 113, 113),
                    egui::Color32::from_rgb(8, 14, 24),
                )
            } else if let Some((label, _)) = restriction.as_ref() {
                (
                    *label,
                    BOT_BLOCKED_COLOR,
                    egui::Color32::from_rgb(255, 240, 240),
                )
            } else {
                (
                    "Download",
                    egui::Color32::from_rgb(16, 190, 255),
                    egui::Color32::from_rgb(8, 14, 24),
                )
            };
            let button = egui::Button::new(egui::RichText::new(label).size(18.0).color(text_color))
                .fill(fill)
                .corner_radius(egui::CornerRadius::same(18));

            if pointing(ui.add_sized([ui.available_width(), 48.0], button)).clicked() {
                if app.download_in_progress {
                    app.request_cancel_download();
                } else {
                    app.start_download_from_clipboard();
                }
            }
        });

    if let Some((_, message)) = restriction.as_ref() {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(format!("{message}。数分待ってから再試行してください。"))
                .size(11.5)
                .color(egui::Color32::from_rgb(252, 165, 165)),
        );
    }

    ui.add_space(8.0);
    render_progress_panel(ui, ctx, app);
    ui.add_space(16.0);

    ui.label(
        egui::RichText::new("Downloads")
            .size(13.0)
            .color(egui::Color32::from_rgb(226, 232, 240)),
    );
    ui.label(
        egui::RichText::new("リストをドラッグしてVDMXへドロップ")
            .size(11.5)
            .color(egui::Color32::from_rgb(130, 140, 160)),
    );
    ui.add_space(8.0);

    let list_height = ui.available_height();
    egui::Frame::NONE
        .fill(panel_fill)
        .stroke(panel_stroke)
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(content_margin, content_margin))
        .show(ui, |ui| {
            ui.set_min_height(list_height);
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 6,
                    right: 0,
                    top: 6,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    render_download_list(ui, ctx, app, frame, list_height);
                });
        });
}

fn render_search_section(
    // 検索画面の描画先UI
    ui: &mut egui::Ui,
    // 入力状態や再描画を扱うコンテキスト
    ctx: &egui::Context,
    // 検索入力の状態を保持するアプリ状態
    app: &mut DownloaderApp,
    // ネイティブドラッグなどフレーム操作に利用
    frame: &eframe::Frame,
) {
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("Search")
            .size(13.0)
            .color(egui::Color32::from_rgb(226, 232, 240)),
    );
    ui.add_space(8.0);

    let changed = render_search_input(ui, app);
    if changed {
        app.mark_search_dirty();
    }
    ui.add_space(8.0);

    ui.label(
        egui::RichText::new("設定で検索対象フォルダ（外付けSSD等）を指定してください。")
            .size(11.5)
            .color(egui::Color32::from_rgb(130, 140, 160)),
    );
    ui.add_space(8.0);

    let list_height = ui.available_height();
    egui::Frame::NONE
        .fill(egui::Color32::from_rgb(24, 30, 45))
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(36, 44, 62)))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(3, 3))
        .show(ui, |ui| {
            ui.set_min_height(list_height);
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 0,
                    top: 10,
                    bottom: 10,
                })
                .show(ui, |ui| {
                    render_search_results_list(ui, ctx, app, frame, list_height);
                });
        });
}

fn render_search_input(
    // 検索入力欄の描画先UI
    ui: &mut egui::Ui,
    // 検索クエリ文字列を保持するアプリ状態
    app: &mut DownloaderApp,
) -> bool {
    let mut changed = false;
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(255, 255, 255, 15))
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36),
        ))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            let response = ui.add_sized(
                [ui.available_width(), 24.0],
                egui::TextEdit::singleline(&mut app.search_query)
                    .hint_text("ファイル名またはメタ情報で検索...")
                    .text_color(egui::Color32::from_rgb(226, 232, 240))
                    .frame(egui::Frame::NONE),
            );
            if response.changed() {
                changed = true;
            }
        });
    changed
}

fn render_search_results_list(
    // 検索結果リストの描画先UI
    ui: &mut egui::Ui,
    // カーソル位置など入力情報の取得に使用
    ctx: &egui::Context,
    // 検索入力文字列の参照元
    app: &mut DownloaderApp,
    // ドラッグ開始時にOSへ通知するためのフレーム
    frame: &eframe::Frame,
    // 一覧の最大表示高さ
    list_height: f32,
) {
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .max_height(list_height)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if app.search_query.trim().is_empty() {
                return;
            }

            if let Some(err) = &app.search_error {
                ui.label(
                    egui::RichText::new(err)
                        .size(12.5)
                        .color(egui::Color32::from_rgb(248, 113, 113)),
                );
                return;
            }

            if app.search_results.is_empty() {
                ui.label(
                    egui::RichText::new("該当するファイルはありませんでした")
                        .size(12.5)
                        .color(egui::Color32::from_rgb(120, 130, 150)),
                );
                return;
            }

            let entries = app
                .search_results
                .iter()
                .map(|hit| (hit.file_name.clone(), hit.path.clone()))
                .collect::<Vec<_>>();
            let previous_spacing = ui.spacing().item_spacing;
            ui.spacing_mut().item_spacing = egui::vec2(previous_spacing.x, 0.0);
            let font_id = egui::FontId::proportional(FILE_NAME_FONT_SIZE);

            // ファイルリストの表示UIを制御
            for (file_name, path_string) in &entries {
                let path = std::path::PathBuf::from(path_string);
                render_file_row(
                    ui,
                    ctx,
                    app,
                    frame,
                    file_name,
                    &path,
                    ui.make_persistent_id((path_string, "search_drag_row")),
                    None,
                    &font_id,
                );
            }
            ui.spacing_mut().item_spacing = previous_spacing;
        });
}

fn render_download_list(
    // ダウンロード一覧の描画先UI
    ui: &mut egui::Ui,
    // カーソル位置など入力情報の取得に使用
    ctx: &egui::Context,
    // ダウンロード済みファイル一覧の参照元
    app: &mut DownloaderApp,
    // ドラッグ開始時にOSへ通知するためのフレーム
    frame: &eframe::Frame,
    // 一覧の最大表示高さ
    list_height: f32,
) {
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .max_height(list_height)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if app.downloaded_files.is_empty() {
                ui.label(
                    egui::RichText::new("まだダウンロードがありません。")
                        .size(12.5)
                        .color(egui::Color32::from_rgb(120, 130, 150)),
                );
                return;
            }
            let files = app.downloaded_files.clone();
            let mut remove_paths = Vec::new();
            let previous_spacing = ui.spacing().item_spacing;
            ui.spacing_mut().item_spacing = egui::vec2(previous_spacing.x, 0.0);
            let font_id = egui::FontId::proportional(FILE_NAME_FONT_SIZE);
            for path in &files {
                let filename = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown");
                let should_remove = render_file_row(
                    ui,
                    ctx,
                    app,
                    frame,
                    filename,
                    path,
                    ui.make_persistent_id((path, "drag_row")),
                    Some(ui.make_persistent_id((path, "remove_button"))),
                    &font_id,
                );
                if should_remove {
                    remove_paths.push(path.clone());
                }
            }
            ui.spacing_mut().item_spacing = previous_spacing;

            if !remove_paths.is_empty() {
                for path in remove_paths {
                    app.delete_download(&path);
                }
            }
        });
}

fn render_file_row(
    // 行を描画するUI
    ui: &mut egui::Ui,
    // ポインタ状態など入力取得に使用
    ctx: &egui::Context,
    // ネイティブドラッグ開始に必要なアプリ状態
    app: &mut DownloaderApp,
    // OSドラッグ通知に使うフレーム
    frame: &eframe::Frame,
    // 表示するファイル名
    file_name: &str,
    // ドラッグ対象パス
    drag_path: &std::path::Path,
    // 行のドラッグ検知用ID
    drag_id: egui::Id,
    // 削除ボタン用ID（Noneならボタンなし）
    remove_id: Option<egui::Id>,
    // 文字幅計測と描画に使うフォント
    font_id: &egui::FontId,
) -> bool {
    // スクロールバーとの重なりを防ぐための余白を追加
    let scroll_margin = 24.0;
    let row_width = (ui.available_width() - scroll_margin).max(0.0);
    let row_height = 62.0;
    let row_padding_x = 12.0;
    let remove_width = 28.0;
    let remove_height = 28.0;
    let remove_spacing = 8.0;
    let reserve_remove_width = if remove_id.is_some() {
        remove_width + remove_spacing
    } else {
        0.0
    };
    let text_max_width = (row_width - row_padding_x * 2.0 - reserve_remove_width).max(0.0);
    let text = truncate_with_ellipsis(ui, file_name, text_max_width, font_id);

    let (row_rect, row_response) =
        ui.allocate_exact_size(egui::vec2(row_width, row_height), egui::Sense::hover());
    let row_rect = row_rect.round_to_pixels(ctx.pixels_per_point());
    let base_fill = egui::Color32::from_rgb(24, 30, 45);
    let hover_fill = egui::Color32::from_rgb(24, 48, 70);
    let row_hovered = row_response.hovered()
        || ctx.input(|i| {
            i.pointer
                .latest_pos()
                .is_some_and(|pos| row_rect.contains(pos))
        });
    let fill = if row_hovered { hover_fill } else { base_fill };
    ui.painter()
        .rect_filled(row_rect, egui::CornerRadius::same(0), fill);

    let inner_rect = row_rect.shrink2(egui::vec2(row_padding_x, 0.0));
    let text_color = egui::Color32::from_rgb(220, 230, 245);
    // テキストの垂直位置を微調整（視覚的な中央揃えのため少し上にずらす）
    let text_offset_y = -2.0;
    let galley =
        ui.fonts_mut(|fonts| fonts.layout_job(file_name_layout_job(&text, font_id, text_color)));
    let text_pos = egui::pos2(
        inner_rect.left(),
        inner_rect.center().y - galley.size().y * 0.5 + text_offset_y,
    );
    ui.painter().galley(text_pos, galley, text_color);

    let mut drag_rect = row_rect;
    let mut should_remove = false;
    if let Some(remove_id) = remove_id {
        let remove_rect = egui::Rect::from_min_size(
            egui::pos2(
                row_rect.right() - row_padding_x - remove_width,
                row_rect.center().y - remove_height * 0.5,
            ),
            egui::vec2(remove_width, remove_height),
        );
        let remove_hovered = ctx.input(|i| {
            i.pointer
                .latest_pos()
                .is_some_and(|pos| remove_rect.contains(pos))
        });
        let remove_color = if remove_hovered {
            egui::Color32::from_rgb(252, 165, 165)
        } else {
            egui::Color32::from_rgb(200, 210, 230)
        };
        let remove_response = pointing(ui.interact(remove_rect, remove_id, egui::Sense::click()));
        paint_remove_cross(ui.painter(), remove_rect.center(), remove_color);
        if remove_response.clicked() {
            should_remove = true;
        }
        let max_x = remove_rect.left().min(row_rect.right());
        if max_x > row_rect.left() {
            drag_rect =
                egui::Rect::from_min_max(row_rect.min, egui::pos2(max_x, row_rect.bottom()));
        }
    }

    let drag_response = pointing(ui.interact(drag_rect, drag_id, egui::Sense::click_and_drag()));
    if drag_response.drag_started_by(egui::PointerButton::Primary) {
        app.start_native_drag(frame, drag_path);
    }

    should_remove
}

// フォントに削除記号のグリフがなくても文字化けしないよう、×印を線分で描画する。
fn paint_remove_cross(painter: &egui::Painter, center: egui::Pos2, color: egui::Color32) {
    let offset = egui::vec2(4.0, 4.0);
    let stroke = egui::Stroke::new(1.5, color);
    painter.line_segment([center - offset, center + offset], stroke);
    painter.line_segment(
        [
            center + egui::vec2(-offset.x, offset.y),
            center + egui::vec2(offset.x, -offset.y),
        ],
        stroke,
    );
}

fn render_progress_panel(
    // 進捗パネルの描画先UI
    ui: &mut egui::Ui,
    // アニメーション時間や再描画依頼に使用
    ctx: &egui::Context,
    // 進捗表示に必要な読み取り専用アプリ状態
    app: &DownloaderApp,
) {
    let idle = !app.progress_visible;
    let opacity = if idle { 0.6 } else { 1.0 };

    // Bot対策の遅延を検出している間は、パネル全体を黄色系の警告表示に切り替える。
    let warning = app.bot_guard.warning();

    let panel_fill = apply_opacity(
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 13),
        opacity,
    );
    let panel_stroke = if warning.is_some() {
        apply_opacity(BOT_WARNING_COLOR, 0.75)
    } else {
        apply_opacity(
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 20),
            opacity,
        )
    };
    let label_color = apply_opacity(egui::Color32::from_rgb(203, 213, 225), opacity);

    egui::Frame::NONE
        .fill(panel_fill)
        .stroke(egui::Stroke::new(1.0, panel_stroke))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 10,
            bottom: 10,
        })
        .show(ui, |ui| {
            let label_text = if app.progress_message.is_empty() {
                "待機中..."
            } else {
                app.progress_message.as_str()
            };
            ui.label(
                egui::RichText::new(label_text)
                    .size(12.0)
                    .color(label_color)
                    .strong(),
            );

            if let Some(warning) = warning.as_ref() {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!("⚠ {warning}"))
                        .size(11.5)
                        .color(BOT_WARNING_TEXT_COLOR)
                        .strong(),
                );
                // 警告が期限切れになったタイミングで元の表示へ戻すため再描画を要求する。
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }

            ui.add_space(6.0);

            let bar_height = 12.0;
            let bar_width = ui.available_width();
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(bar_width, bar_height), egui::Sense::hover());

            let track_color = apply_opacity(
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 31),
                opacity,
            );
            let bar_fill = if warning.is_some() {
                apply_opacity(BOT_WARNING_COLOR, opacity)
            } else {
                apply_opacity(egui::Color32::from_rgb(56, 189, 248), opacity)
            };
            let rounding = egui::CornerRadius::same(8);

            ui.painter().rect_filled(rect, rounding, track_color);

            if app.progress_visible {
                if app.progress_value < 0.0 {
                    let t = ctx.input(|input| input.time) as f32;
                    let speed = 0.6f32;
                    let segment_fraction = 0.28f32;
                    let phase = (t * speed) % 1.0;
                    let start = phase * (1.0 + segment_fraction) - segment_fraction;
                    let end = start + segment_fraction;
                    let start_px = rect.left() + rect.width() * start;
                    let end_px = rect.left() + rect.width() * end;
                    let seg_min = start_px.max(rect.left());
                    let seg_max = end_px.min(rect.right());
                    if seg_max > seg_min {
                        let seg_rect = egui::Rect::from_min_max(
                            egui::pos2(seg_min, rect.top()),
                            egui::pos2(seg_max, rect.bottom()),
                        );
                        ui.painter().rect_filled(seg_rect, rounding, bar_fill);
                    }
                    ctx.request_repaint();
                } else {
                    let progress = app.progress_value.clamp(0.0, 1.0);
                    if progress > 0.0 {
                        let fill_width = rect.width() * progress;
                        let fill_rect = egui::Rect::from_min_max(
                            rect.min,
                            egui::pos2(rect.left() + fill_width, rect.bottom()),
                        );
                        ui.painter().rect_filled(fill_rect, rounding, bar_fill);
                    }
                }
            }
        });
}

fn apply_opacity(
    // ベースとなる色
    color: egui::Color32,
    // 0.0〜1.0の透過率
    opacity: f32,
) -> egui::Color32 {
    let alpha = (color.a() as f32 * opacity).round().clamp(0.0, 255.0) as u8;
    egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn truncate_with_ellipsis(
    // フォント計測に使うUI
    ui: &egui::Ui,
    // 表示したい元の文字列
    text: &str,
    // 収めたい最大幅（px）
    max_width: f32,
    // 計測に使うフォント指定
    font_id: &egui::FontId,
) -> String {
    if max_width <= 0.0 {
        return "...".to_string();
    }

    let ellipsis = "...";
    let ellipsis_width = text_width(ui, ellipsis, font_id);
    if text_width(ui, text, font_id) <= max_width {
        return text.to_string();
    }
    if ellipsis_width >= max_width {
        return ellipsis.to_string();
    }

    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect();
        let width = text_width(ui, &(candidate.clone() + ellipsis), font_id);
        if width <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    let mut out: String = chars[..low].iter().collect();
    out.push_str(ellipsis);
    out
}

fn text_width(
    // フォント計測に使うUI
    ui: &egui::Ui,
    // 測定対象の文字列
    text: &str,
    // 計測に使うフォント指定
    font_id: &egui::FontId,
) -> f32 {
    ui.fonts_mut(|fonts| {
        fonts
            .layout_job(file_name_layout_job(text, font_id, egui::Color32::WHITE))
            .size()
            .x
    })
}

fn file_name_layout_job(
    text: &str,
    font_id: &egui::FontId,
    color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    // 空白の連なりと文字の連なりで字間を変え、詰めた字間でも単語の区切りを残す。
    for (is_space, run) in whitespace_runs(text) {
        job.append(
            run,
            0.0,
            egui::TextFormat {
                font_id: font_id.clone(),
                extra_letter_spacing: if is_space {
                    FILE_NAME_SPACE_LETTER_SPACING
                } else {
                    FILE_NAME_LETTER_SPACING
                },
                color,
                ..Default::default()
            },
        );
    }
    job
}

// 文字列を空白の連なりと非空白の連なりへ交互に分割する。
fn whitespace_runs(text: &str) -> Vec<(bool, &str)> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    let mut current: Option<bool> = None;
    for (index, ch) in text.char_indices() {
        let is_space = ch.is_whitespace();
        if current == Some(is_space) {
            continue;
        }
        if let Some(previous) = current {
            runs.push((previous, &text[start..index]));
        }
        start = index;
        current = Some(is_space);
    }
    if let Some(previous) = current {
        runs.push((previous, &text[start..]));
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::whitespace_runs;

    #[test]
    fn splits_file_name_into_alternating_space_and_text_runs() {
        assert_eq!(
            whitespace_runs("My Video 01.mp4"),
            vec![
                (false, "My"),
                (true, " "),
                (false, "Video"),
                (true, " "),
                (false, "01.mp4"),
            ]
        );
        // 全角スペースと連続スペースもまとめて空白として扱う。
        assert_eq!(
            whitespace_runs("日本語　の  動画"),
            vec![
                (false, "日本語"),
                (true, "　"),
                (false, "の"),
                (true, "  "),
                (false, "動画"),
            ]
        );
        assert_eq!(whitespace_runs(""), vec![]);
    }
}
