use super::*;

impl LiveMarkdownView {
    /// This frame's group window for row virtualization (`None` = small doc,
    /// render everything on the legacy path).
    ///
    /// Large markdown docs build thousands of row elements per frame; each
    /// costs layout + paint on the UI thread (~0.1ms/row in debug), so every
    /// blink tick / cursor move / theme refresh freezes the app. Only the
    /// viewport window (+ overscan) becomes elements; spacers preserve total
    /// scroll height. Group granularity keeps code cards, quotes and tables
    /// whole. Heights self-correct: measured child bounds feed back into
    /// `group_heights`, estimates cover the rest.
    fn virtual_window(
        &mut self,
        geometry: &PlanGeometry,
        row_count: usize,
        cursor_line: usize,
        text_version: u64,
        geometry_revision: u64,
        want_caret: bool,
    ) -> Option<(usize, usize, f32, f32)> {
        let ginfo = &geometry.ginfo;
        let g = ginfo.len();
        // 小文档整篇渲染省掉一层间接；但「组少」必须和「行少」同时成立，
        // 否则长代码块组成的文档会被整篇建出来（见 `VIRTUALIZE_ROWS`）。
        if renders_whole_document(g, row_count) {
            self.virt_prefix.clear();
            self.virt_group_lines.clear();
            self.virt_lo = 0;
            self.virt_hi = 0;
            self.virt_top_off = 0;
            self.last_window = None;
            self.last_window_counts.clear();
            return None;
        }
        // Text edits shift group indices, but measured heights are kept:
        // dropping the whole map on every keystroke reverts to estimates
        // for a frame (scroll-height flicker + re-measure churn). Stale
        // entries self-correct below via measured child bounds; only a
        // viewport-width change (rewrap) needs a full clear.
        // `heights_version` still tracks the last text revision for tests.
        let text_changed = text_version != self.heights_version;
        if text_changed {
            self.heights_version = text_version;
            // Only a rebuilt `PlanGeometry` can change the group list / row
            // counts / calibration buckets that feed the prefix sum. A plain
            // text edit usually keeps it identical; the measured-height
            // feedback below still marks the prefix dirty if a visible group
            // actually reflowed. Unconditionally invalidating here made every
            // keystroke O(groups) (≈6.7k at 20k lines) even for a prose edit.
            if geometry_revision != self.virt_geometry_revision {
                self.prefix_dirty = true;
            }
        }
        self.virt_geometry_revision = geometry_revision;
        // 上帧几何快照（锚定补偿用）：prefix 逐帧重算会漂，`lo` 越大顶部占位
        // 跳变越大；用同一 anchor 的新旧差修正 scroll offset，视口内容不动。
        // 缓冲复用：`mem::take` 接管上帧的 prefix（容量留用），避免每帧克隆
        // 整份 `Vec<f32>`。
        let mut old_prefix = std::mem::take(&mut self.virt_prefix);
        let old_window = self.last_window;
        let old_same_shape = old_prefix.len() == g + 1;
        // Wrapping follows viewport width: re-measure after resize.
        let vp = self.scroll.bounds();
        let vp_w = f32::from(vp.size.width);
        if vp_w > 0.0 && (self.last_vp_width - vp_w).abs() > 1.0 {
            self.group_heights.clear();
            self.last_mermaid_image_h.clear();
            self.prefix_dirty = true;
        }
        self.last_vp_width = vp_w;
        // Feed back last frame's measured heights. Children are
        // [top spacer?] + window groups (each 1 child, except revealed
        // tables which expand to N row children) + [bottom spacer?].
        // The old code assumed 1 group = 1 child, so a revealed table
        // shifted every later group's height onto the wrong index and the
        // prefix/total jumped each frame (bottom-up scroll抖动).
        if let Some((plo, phi)) = self.last_window
            && phi < g
            && self.last_window_counts.len() == phi - plo + 1
        {
            let counts = std::mem::take(&mut self.last_window_counts);
            let top_off = usize::from(plo > 0);
            let bot_off = usize::from(phi + 1 < g);
            let expected: usize = counts.iter().sum::<usize>() + top_off + bot_off;
            let mut count = 0usize;
            while count < expected && self.scroll.bounds_for_item(count).is_some() {
                count += 1;
            }
            if count == expected {
                // Pitch-based measurement: group height = distance from its
                // first child's top to the next child's top. Unlike
                // border-box sums this captures the inter-element margins
                // the flex column adds between rows/cards; missing them
                // underestimated the total by hundreds of px and the
                // scrollbar thumb lied about position/size.
                let mut tops: Vec<f32> = Vec::with_capacity(expected + 1);
                for ix in 0..expected {
                    // Guaranteed `Some` by the count check above.
                    match self.scroll.bounds_for_item(ix) {
                        Some(b) => tops.push(f32::from(b.origin.y)),
                        None => break,
                    }
                }
                if tops.len() == expected {
                    let last_bottom = self
                        .scroll
                        .bounds_for_item(expected - 1)
                        .map(|b| f32::from(b.origin.y) + f32::from(b.size.height));
                    let mut first_of = top_off;
                    for (k, c) in counts.iter().enumerate() {
                        let h = if k + 1 < counts.len() || bot_off == 1 {
                            // Next top exists: a group child or the bottom
                            // spacer (its top is the content end, so the
                            // last group's trailing margin is included).
                            tops[first_of + c] - tops[first_of]
                        } else if let Some(bb) = last_bottom {
                            // At the very end: no bottom spacer, and the
                            // trailing margin sits outside content_size
                            // (matches scrollbar max semantics).
                            bb - tops[first_of]
                        } else {
                            first_of += *c;
                            continue;
                        };
                        if h > 0.0 {
                            // Only a *changed* height invalidates the prefix
                            // sum. Re-measuring the same value (the steady
                            // state for every settled group) must not force a
                            // full O(groups) rebuild every frame.
                            match self.group_heights.get(&(plo + k)) {
                                Some(&old) if (old - h).abs() < 0.01 => {}
                                _ => {
                                    self.group_heights.insert(plo + k, h);
                                    self.prefix_dirty = true;
                                }
                            }
                        }
                        first_of += *c;
                    }
                }
            }
        }
        // 同帧 Mermaid 高度同步：后台异步渲染完成后，本帧 `Group::Fence` 会立刻
        // 把短源码占位替换成高大的 `MermaidCanvasElement`。`bounds_for_item` 此时
        // 仍是上一帧（源码态）的高度，若等到下一帧才修正，视口上方的块撑开会造成
        // 1 帧向上跳动（把上方节点闪入视口，随后下一帧锚定补偿再拉回）。
        // 在这里抢先用已知的图展示高度更新 `group_heights` 并标脏 `prefix_dirty`，
        // 让本帧的锚定补偿与实际渲染同帧完成；下一帧仍由 `bounds_for_item` 精确校准。
        for block in &geometry.mermaid_blocks {
            let Some(&gi_u32) = geometry.group_of_row.get(block.block_id) else {
                continue;
            };
            let gi = gi_u32 as usize;
            if gi >= g {
                continue;
            }
            let near_window = old_window.is_some_and(|(olo, ohi)| {
                gi >= olo.saturating_sub(OVERSCAN_GROUPS) && gi <= ohi + OVERSCAN_GROUPS
            });
            if !near_window && !self.group_heights.contains_key(&gi) {
                continue;
            }
            let show_image_now = !self.show_source
                && !self.mermaid.is_showing_code(block.block_id)
                && matches!(self.mermaid.body(&block.source), MermaidBody::Image { .. });
            if show_image_now {
                if let MermaidBody::Image { image, .. } = self.mermaid.body(&block.source) {
                    let (nat_w, nat_h) = image.natural_size();
                    let wide = self.block_is_wide(block.block_id);
                    let (_, dh) = match self.mermaid.zoom(block.block_id) {
                        Some(z) => zoomed_size((nat_w, nat_h), z),
                        None if wide => match self.mermaid_viewport_w(block.block_id) {
                            Some(vp) => image.fit_width(vp),
                            None => image.display_size(),
                        },
                        None => image.display_size(),
                    };
                    let prev_dh = self.last_mermaid_image_h.get(&gi).copied();
                    if prev_dh.is_none_or(|p| (p - dh).abs() >= 0.5) {
                        let (g_first, g_last) = ginfo[gi].2;
                        let mt = if g_first == 0 { 0.0 } else { 16.0 };
                        let mb = if g_last + 1 >= row_count { 0.0 } else { 20.0 };
                        // code_block: padding(14+14) + border(1+1) + lang header pt(24) = 54
                        let est_h = dh + 54.0 + mt + mb;
                        self.group_heights.insert(gi, est_h);
                        self.prefix_dirty = true;
                        self.last_mermaid_image_h.insert(gi, dh);
                    }
                }
            } else {
                self.last_mermaid_image_h.remove(&gi);
            }
        }
        // Prefix sums over measured heights, per-row-kind calibrated
        // estimates for the rest (see `Group::cal_bucket`). Rates are
        // derived from the currently measured groups every frame, so no
        // persistent state can drift; unknown buckets fall back to the
        // global mean, then `EST_LINE_H`.
        // Per-bucket median pitch: each measured group contributes one
        // sample `v = h / rows`. The mean proved fragile: two trailing
        // margin-less blank groups (pitch 26) dragged the blank-bucket mean
        // 48.0 -> 46.9, swinging the total by ~600px on next measure.
        // Median over >=4 groups is immune to those outliers and to the
        // 38/58 blank phase mix (median ~= 48, errors cancel in total).
        fn median(vals: &mut [f32]) -> f32 {
            vals.sort_by(|a, b| a.total_cmp(b));
            let n = vals.len();
            if n % 2 == 1 {
                vals[n / 2]
            } else {
                (vals[n / 2 - 1] + vals[n / 2]) * 0.5
            }
        }
        // The rate samples only feed the prefix sum below, so they are skipped
        // together with it on an unchanged frame.
        let need_rates = self.prefix_dirty || old_prefix.len() != g + 1;
        let mut kind_vals: Vec<Vec<f32>> = vec![Vec::new(); 20];
        let mut all_vals: Vec<f32> = Vec::new();
        for (i, (r, b, _)) in ginfo.iter().enumerate() {
            if !need_rates {
                break;
            }
            if let Some(h) = self.group_heights.get(&i) {
                // The last group is measured border-box (no next top, no
                // trailing margin) and trailing blanks collapse their
                // margins (26 vs 58 mid-doc): neither is a pitch sample,
                // feeding them in would bias the shared rates.
                if i + 1 >= g && g > 1 {
                    continue;
                }
                let v = (*h / (*r as f32).max(1.0)).clamp(8.0, 96.0);
                kind_vals[*b as usize].push(v);
                all_vals.push(v);
            }
        }
        // Fallback chain: bucket median -> global median -> pitch default.
        // `EST_LINE_H` is the border-box-era row height and no longer a
        // valid pitch fallback (it misses ~12px of margins per group).
        let global_rate = if all_vals.is_empty() {
            EST_PITCH_H
        } else {
            median(&mut all_vals).clamp(8.0, 96.0)
        };
        let mut kind_rate = [global_rate; 20];
        for k in 0..20 {
            if kind_vals[k].len() >= 4 {
                kind_rate[k] = median(&mut kind_vals[k]).clamp(8.0, 96.0);
            }
        }
        // Trailing-blank prior: the last two groups' blanks render
        // without block margins (measured 26 = line height vs 38/58
        // mid-doc pitch). Estimating them at pitch rates injects ~32px
        // per group of one-time settling jump on first bottom arrival.
        let is_trailing_blank = |i: usize| -> bool {
            if i + 2 < g {
                return false;
            }
            matches!(ginfo.get(i).map(|(_, b, _)| *b), Some(10..=19))
        };
        // Reuse the previous prefix sum when nothing that feeds it changed
        // (an idle/blink frame, or a scroll that did not move the window).
        // The scan covers every group, so skipping it is what keeps the frame
        // cost independent of document size. `old_prefix` was `mem::take`n
        // above, so it is ours to reuse or drop.
        // `prefix` is the freshly computed sum; `old_prefix` is last frame's
        // (used by the anchor compensation to detect drift).
        let mut prefix = Vec::with_capacity(g + 1);
        if need_rates {
            prefix.clear();
            prefix.push(0.0f32);
            for (i, (rows, b, _)) in ginfo.iter().enumerate() {
                let h = self.group_heights.get(&i).copied().unwrap_or_else(|| {
                    if is_trailing_blank(i) {
                        (*rows as f32) * EST_LINE_H
                    } else {
                        (*rows as f32) * kind_rate[*b as usize]
                    }
                });
                prefix.push(prefix[i] + h);
            }
            self.prefix_dirty = false;
        } else {
            // Unchanged inputs: last frame's sum is still exact. Take the
            // buffer instead of copying all groups (the anchor compensation
            // below only runs when the prefix was rebuilt).
            prefix = std::mem::take(&mut old_prefix);
        }
        // Viewport window in content pixels (scroll-anchored).
        let vp_h = f32::from(vp.size.height);
        let mut off_y = -f32::from(self.scroll.offset().y);
        // 锚定补偿：锚点取旧空间下视口顶部 group（不是窗口顶部，也不是
        // 内容末端——两者都会把锚点下方新实测 group 的修正漏成视口位移），
        // 组内按比例跟随；视口下方（含底部）的修正由底部占位吸收，视口内容
        // 保持不动，用户滚轮位移被完整保留。
        if need_rates && !text_changed && !want_caret && vp_h > 0.0 && old_same_shape {
            // First group whose *end* is past the viewport top: binary search
            // instead of a linear scan (O(log g) per frame).
            let k = old_prefix.partition_point(|&p| p <= off_y);
            let a = k.saturating_sub(1).min(g - 1);
            let h_old = (old_prefix[a + 1] - old_prefix[a]).max(1.0);
            let frac = ((off_y - old_prefix[a]) / h_old).clamp(0.0, 1.0);
            let h_new = (prefix[a + 1] - prefix[a]).max(1.0);
            let want = prefix[a] + frac * h_new;
            if (want - off_y).abs() > 0.01 && (want - off_y).abs() < 4000.0 {
                let cur = self.scroll.offset();
                self.scroll.set_offset(gpui::point(cur.x, -px(want)));
                off_y = want;
            }
        }
        let (mut lo, mut hi) = if vp_h <= 0.0 {
            (0, FIRST_WINDOW_GROUPS.min(g - 1))
        } else {
            // lo0: first group ending past the viewport top.
            let lo0 = prefix
                .partition_point(|&p| p <= off_y)
                .saturating_sub(1)
                .min(g - 1);
            // hi0: last group starting before the viewport bottom.
            let hi0 = prefix
                .partition_point(|&p| p < off_y + vp_h)
                .saturating_sub(1)
                .min(g - 1);
            (
                lo0.saturating_sub(OVERSCAN_GROUPS),
                (hi0 + OVERSCAN_GROUPS).min(g - 1),
            )
        };
        // 窗口迟滞：小幅滚动复用上帧窗口（overscan 覆盖视口），避免 lo/hi
        // 逐 group 步进带动顶部占位跳变；该跳变是底部回滚上下抖动的直接观感。
        if !text_changed
            && !want_caret
            && old_same_shape
            && let Some((olo, ohi)) = old_window
            && ohi < g
            && olo <= ohi
            && lo.abs_diff(olo) <= WIN_HYST_GROUPS
            && hi.abs_diff(ohi) <= WIN_HYST_GROUPS
            && (olo == 0 || prefix[olo] <= off_y + 1.0)
            && (ohi + 1 == g || off_y + vp_h <= prefix[ohi + 1] + 1.0)
        {
            lo = olo;
            hi = ohi;
        }
        // Caret edits/moves must land inside the window: the caret row has to
        // be *built* so the scroll logic can measure and reveal it (and so the
        // caret paints). `ginfo` is ordered by line range, so the containing
        // group is a binary search (the old linear scan ran every caret frame).
        if want_caret {
            let gc = match ginfo.binary_search_by(|(_, _, (a, b))| {
                if cursor_line < *a {
                    std::cmp::Ordering::Greater
                } else if cursor_line > *b {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                Ok(i) => i,
                Err(_) => g - 1,
            };
            if gc < lo || gc > hi {
                lo = gc.saturating_sub(OVERSCAN_GROUPS);
                hi = (gc + OVERSCAN_GROUPS + 64).min(g - 1);
            }
        }
        self.virt_prefix = prefix;
        // `virt_group_lines` mirrors the cached geometry's line ranges; only
        // copy it when the geometry changed (otherwise the existing copy is
        // already exact, and this loop is O(groups) per frame).
        if self.prefix_dirty || self.virt_group_lines.len() != g {
            self.virt_group_lines.clear();
            self.virt_group_lines
                .extend(ginfo.iter().map(|(_, _, lr)| *lr));
        }
        self.virt_lo = lo;
        self.virt_hi = hi;
        self.virt_top_off = usize::from(lo > 0);
        self.last_window = Some((lo, hi));
        self.prune_group_heights(lo, hi);
        let total = self.virt_prefix[g];
        Some((
            lo,
            hi,
            self.virt_prefix[lo],
            total - self.virt_prefix[hi + 1],
        ))
    }

    /// Whether the caret's own row is already inside the viewport.
    ///
    /// Uses [`Self::caret_row_rect`] — the rect recorded by the **previous**
    /// frame's paint. `row_layouts` cannot be consulted here: it is cleared at
    /// the top of `render` and only repopulated during paint, i.e. after this
    /// decision is made, so looking it up always returned `None` and the
    /// caller's "already visible → do not scroll" fast path never engaged.
    ///
    /// The rect is accepted whenever it describes the **same caret line**,
    /// including after an edit changed the text version. Requiring a matching
    /// version was a mistake: it invalidated the rect on every single keystroke,
    /// so typing in a tall container re-armed the element-level scroll and
    /// jumped to the container's top edge on each character — the same
    /// jump-to-header bug as clicking, just triggered by the keyboard. The
    /// rect being one frame old is fine, because staleness is exactly what
    /// [`Self::correct_caret_scroll`] is for: it re-measures the caret row from
    /// the freshly painted layout and nudges by the minimal amount, so an edit
    /// that genuinely reflowed the row still ends up visible. Suppressing the
    /// element-level scroll only ever removes the *gross* jump; the precise
    /// correction still runs.
    ///
    /// `None` when no rect has been recorded yet, or when it describes a
    /// different caret line — a cursor move (arrow keys, Enter, a long jump)
    /// genuinely needs the element-level scroll to reach the new row.
    pub(super) fn caret_row_in_view(&self) -> Option<bool> {
        let (line, _version, doc_top, doc_bottom) = self.caret_row_rect?;
        if line != self.buffer.cursor().line {
            return None;
        }
        let vp_h = f32::from(self.scroll.bounds().size.height);
        if vp_h <= 0.0 {
            return None;
        }
        let vp_top = -f32::from(self.scroll.offset().y);
        let vp_bottom = vp_top + vp_h;
        Some(doc_top >= vp_top - 1.0 && doc_bottom <= vp_bottom + 1.0)
    }

    /// Re-measure the caret row after the frame's layout and correct the scroll
    /// if it ended up outside the viewport.
    ///
    /// This is the row-precise half of the caret scroll (see the call site in
    /// `render`): the element-level scroll can only align a whole container, so
    /// a caret on a late row of a tall table/code card would be left off-screen.
    /// Here the container's measured child bounds are available, so the caret
    /// row's own rect can be derived and the view nudged by the smallest amount.
    ///
    /// Bounded to [`CARET_SCROLL_CORRECTION_PASSES`] frames, one pass each:
    /// moving the scroll changes the row's rect, so a second pass in the same
    /// frame would compute from stale geometry. Re-arming per frame lets the
    /// layout settle (a table toolbar appearing above the grid changes its
    /// height) while keeping each decision exact.
    fn schedule_caret_scroll_correction(&mut self, cx: &mut Context<Self>) {
        // Budget is per scroll request, re-armed by `scroll_to_cursor`; without
        // this the re-arm would loop for as long as the row stayed off-screen.
        if self.caret_scroll_passes == 0 {
            return;
        }
        self.caret_scroll_passes -= 1;
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |view, cx| {
                if !view.scroll_to_cursor {
                    return;
                }
                if view.correct_caret_scroll() {
                    view.schedule_caret_scroll_correction(cx);
                }
            });
        });
    }

    /// One correction pass over the freshly measured caret row.
    ///
    /// Returns `true` when another pass (next frame) could help.
    fn correct_caret_scroll(&mut self) -> bool {
        let line = self.buffer.cursor().line;
        let vp = self.scroll.bounds();
        let vp_h = f32::from(vp.size.height);
        if vp_h <= 0.0 {
            return false;
        }
        // The caret row's rect, in the same space the scroll handle uses:
        // derive it from the row's layout (recorded during paint, which ran
        // with the *current* offset) rather than from stale element bounds.
        let Some(info) = self.row_layouts.get(&line) else {
            return false;
        };
        let (row_top, row_bottom) = (info.doc_top, info.doc_bottom);
        let vp_top = -f32::from(self.scroll.offset().y);
        let vp_bottom = vp_top + vp_h;
        let row_h = (row_bottom - row_top).max(1.0);
        let target_top = if self.typewriter_mode {
            (row_top - (vp_h - row_h) / 2.0).max(0.0)
        } else if row_h >= vp_h || row_top < vp_top {
            row_top
        } else if row_bottom > vp_bottom {
            row_bottom - vp_h
        } else {
            self.scroll_to_cursor = false;
            return false; // Already fully visible: never scroll.
        };
        let want = -target_top;
        let cur = self.scroll.offset();
        if (f32::from(cur.y) - want).abs() <= 0.5 {
            self.scroll_to_cursor = false;
            return false;
        }
        self.scroll.set_offset(gpui::point(cur.x, px(want)));
        true
    }

    /// 滚动窗口化：只保留当前窗口 `lo..=hi` ± 余量内的实测高度，其余淘汰。
    /// 淘汰的 group 读取时回退到估算（`prefix` 与速率采样都用 `unwrap_or_else`
    /// 估算兜底），下一帧进入窗口时实测自修正；因此保留内存从「随滚动遍历
    /// 整个大文档持续增长」变为与文档规模无关的常数窗口（M3）。
    pub(super) fn prune_group_heights(&mut self, lo: usize, hi: usize) {
        let before = self.group_heights.len();
        let keep = |gi: usize| {
            hi < lo
                || (gi >= lo.saturating_sub(GROUP_HEIGHT_KEEP_MARGIN)
                    && gi <= hi + GROUP_HEIGHT_KEEP_MARGIN)
        };
        self.group_heights.retain(|&gi, _| keep(gi));
        self.last_mermaid_image_h.retain(|&gi, _| keep(gi));
        if self.group_heights.len() != before {
            self.prefix_dirty = true;
        }
    }
}

/// 代码 / mermaid 卡片左上角胶囊的基础样式（mermaid「预览 | 源码」等 tab 与
/// 语言徽章共用同一套数值：10px 字号、600 字重、14px 行高、圆角 5、上下 2
/// 左右 9 内边距）。
///
/// 调用方补颜色与交互：tab 挂 `cursor_pointer`/`on_click`，语言徽章只复用
/// 样式、不可点击。
pub(super) fn card_pill(bg: Hsla, fg: Hsla) -> gpui::Div {
    div()
        .px(px(9.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(bg)
        .text_size(px(10.0))
        .line_height(px(14.0))
        .font_weight(gpui::FontWeight(600.))
        .text_color(fg)
}

impl Render for LiveMarkdownView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme_shared();
        let ui = theme.ui;
        let editor_bg = cx.theme().editor_background();
        let editor_surface = cx.theme().editor_surface(1.06);
        let editor_hover = cx.theme().editor_surface(1.08);
        let editor_float = cx.theme().editor_surface(1.10);
        let is_dark = theme.appearance.is_dark();
        let style = MarkdownStyle::themed(window, cx);
        let colors = LiveColors::resolve(&style, &theme);
        let focused = self.focus.is_focused(window);
        let cursor = self.buffer.cursor();
        let selection = self.buffer.selection().map(|(mut s, mut e)| {
            if e < s {
                std::mem::swap(&mut s, &mut e);
            }
            (s, e)
        });

        // 选区格式工具栏位置：用上一帧 `row_layouts` 的文本排版算选区起点/
        // 终点的窗口坐标；选区变化时额外补一帧，让下一帧用刚布局完的新
        // 坐标修正（只补一帧，不形成渲染循环）。
        let sel_key = selection.map(|(s, e)| (self.buffer.text_version(), s, e));
        if self.selection_toolbar_seen != sel_key {
            self.selection_toolbar_seen = sel_key;
            if sel_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let selection_toolbar_pos = selection.and_then(|(s, e)| {
            if !focused
                || self.read_only
                || !self.selection_toolbar_enabled
                || s.line != e.line
                || self.planned_version != self.buffer.text_version()
                || self.cursor_in_table()
            {
                return None;
            }
            let info = self.row_layouts.get(&s.line)?;
            let row = self.planned.iter().find(|r| r.line == s.line)?;
            let text = self.buffer.line(s.line)?;
            let chars = text.chars().count();
            let b0 = byte_for_col(text, s.col.min(chars));
            let b1 = byte_for_col(text, e.col.min(chars));
            let v0 = vis_for_src(&row.plan.segs, b0).min(info.text_len);
            let v1 = vis_for_src(&row.plan.segs, b1).min(info.text_len);
            let p0 = info.layout.position_for_index(v0)?;
            let p1 = info.layout.position_for_index(v1).unwrap_or(p0);
            let same_row = f32::from(p0.y) == f32::from(p1.y);
            let x = if same_row {
                (f32::from(p0.x) + f32::from(p1.x)) / 2.0
            } else {
                f32::from(p0.x) + 24.0
            };
            // 优先放在选区首行上方 6px；但若选区贴近内容视口顶部（滚动后
            // 常见），上方空间会被标签栏/工具栏标题区占掉——浮层会盖住 Tab
            // 的关闭按钮导致点不到 x。此时改放到选区下方 6px；工具栏总高约
            // 30px，这里按 34px 留余量。
            let vp_top = f32::from(self.scroll.bounds().top());
            let above_y = f32::from(p0.y) - 6.0;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            if above_y >= vp_top + 34.0 {
                Some((gpui::point(px(x), px(above_y)), gpui::Anchor::BottomCenter))
            } else {
                Some((
                    gpui::point(px(x), px(f32::from(p0.y) + line_h + 6.0)),
                    gpui::Anchor::TopCenter,
                ))
            }
        });

        // Slash `/` 语法块补全浮层位置：锚定在 `/` 所在行的字符起点下方
        // （接近视口底部时自动翻转到上方），使用上一帧 `row_layouts` 的窗口坐标；
        // 首次输入 `/`（如空行变非空行）时补一帧，确保坐标基于最新排版。
        let active_slash = if focused && !self.read_only {
            self.slash_menu()
        } else {
            None
        };
        let slash_key = active_slash
            .as_ref()
            .map(|_| (self.buffer.text_version(), cursor.line));
        if self.slash_menu_seen != slash_key {
            self.slash_menu_seen = slash_key;
            if slash_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let slash_menu_pos = active_slash.as_ref().and_then(|(_, items)| {
            let info = self.row_layouts.get(&cursor.line)?;
            let text = self.buffer.line(cursor.line)?;
            let slash_byte = text.find('/').unwrap_or(0);
            let vis = if self.planned_version == self.buffer.text_version() {
                self.planned
                    .iter()
                    .find(|r| r.line == cursor.line)
                    .map(|row| vis_for_src(&row.plan.segs, slash_byte))
                    .unwrap_or(slash_byte)
                    .min(info.text_len)
            } else {
                slash_byte.min(info.text_len)
            };
            let p = info
                .layout
                .position_for_index(vis)
                .or_else(|| info.layout.position_for_index(0))?;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            let vp = self.scroll.bounds();
            if f32::from(p.y) + line_h < f32::from(vp.top())
                || f32::from(p.y) > f32::from(vp.bottom())
            {
                return None;
            }
            let below_y = f32::from(p.y) + line_h + 4.0;
            let above_y = f32::from(p.y) - 4.0;
            let est_h = (items.len() as f32 * 28.0 + 10.0).min(300.0);
            let space_below = f32::from(vp.bottom()) - below_y;
            let space_above = above_y - f32::from(vp.top());
            if space_below >= est_h || space_below >= space_above {
                Some((gpui::point(p.x, px(below_y)), gpui::Anchor::TopLeft))
            } else {
                Some((gpui::point(p.x, px(above_y)), gpui::Anchor::BottomLeft))
            }
        });

        // 链接/图片/锚点路径补全浮层位置：与 Slash 浮层一致，锚定在触发区间起点
        // （`(` 或 `#` 后）下方 4px，贴近视口底部时自动翻转到上方。
        let active_suggest = if focused && !self.read_only {
            self.suggest_menu()
        } else {
            None
        };
        let suggest_key = active_suggest
            .as_ref()
            .map(|_| (self.buffer.text_version(), cursor.line));
        if self.suggest_menu_seen != suggest_key {
            self.suggest_menu_seen = suggest_key;
            if suggest_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let suggest_menu_pos = active_suggest.as_ref().and_then(|(ctx, items)| {
            let info = self.row_layouts.get(&cursor.line)?;
            let text = self.buffer.line(cursor.line)?;
            let chars = text.chars().count();
            let anchor_byte = byte_for_col(text, ctx.start.min(chars));
            let vis = if self.planned_version == self.buffer.text_version() {
                self.planned
                    .iter()
                    .find(|r| r.line == cursor.line)
                    .map(|row| vis_for_src(&row.plan.segs, anchor_byte))
                    .unwrap_or(anchor_byte)
                    .min(info.text_len)
            } else {
                anchor_byte.min(info.text_len)
            };
            let p = info
                .layout
                .position_for_index(vis)
                .or_else(|| info.layout.position_for_index(0))?;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            let vp = self.scroll.bounds();
            if f32::from(p.y) + line_h < f32::from(vp.top())
                || f32::from(p.y) > f32::from(vp.bottom())
            {
                return None;
            }
            let below_y = f32::from(p.y) + line_h + 4.0;
            let above_y = f32::from(p.y) - 4.0;
            let est_h = (items.len() as f32 * 28.0 + 10.0).min(280.0);
            let space_below = f32::from(vp.bottom()) - below_y;
            let space_above = above_y - f32::from(vp.top());
            if space_below >= est_h || space_below >= space_above {
                Some((gpui::point(p.x, px(below_y)), gpui::Anchor::TopLeft))
            } else {
                Some((gpui::point(p.x, px(above_y)), gpui::Anchor::BottomLeft))
            }
        });

        // 光标所在表格是否离内容视口顶部太近：工具栏浮在表格上方（top:-30）
        // 会被滚动视口裁剪/点不到，此时改为叠在表格上沿内侧（top:2），
        // 两种位置都不改变表格的文档流布局（Winc 同样的「上方放不下就贴边
        // 覆盖」策略）。
        let table_toolbar_inside = if let Some(gi) = self
            .planned_geometry
            .group_of_row
            .get(cursor.line)
            .copied()
            .map(|g| g as usize)
            && self.planned_geometry.group_is_table(gi)
            && let Some((a, _)) = self.planned_geometry.group_row_bounds(gi)
        {
            let top_line = self.planned.get(a).map(|r| r.line).unwrap_or(a);
            self.row_layouts
                .get(&top_line)
                .or_else(|| self.row_layouts.get(&cursor.line))
                .and_then(|info| info.layout.position_for_index(0))
                .is_some_and(|p| {
                    f32::from(p.y) - 8.0 < f32::from(self.content_viewport_bounds().top()) + 32.0
                })
        } else {
            false
        };

        // Highlight colors are baked into cached runs; a theme/base-style
        // change (appearance switch, font size change) must invalidate them.
        let hl_key = style_fingerprint(&style, is_dark);
        if self.hl_style_key != hl_key {
            self.hl_style_key = hl_key;
            self.hl.clear();
            self.group_heights.clear();
            self.last_mermaid_image_h.clear();
            self.prefix_dirty = true;
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
        }

        // Blink management (Zed BlinkManager parity): enable on focus+active,
        // disable otherwise. `enable` is idempotent; `disable` is guarded by
        // `blink_on` so unfocused frames don't notify-loop.
        let window_active = window.is_window_active();
        self.ensure_activation_observer(window, cx);
        let want_blink = focused && window_active && !self.read_only;
        if want_blink && !self.blink_on {
            self.blink.update(cx, |b, cx| b.enable(cx));
            self.blink_on = true;
        } else if !want_blink && self.blink_on {
            self.blink.update(cx, |b, cx| b.disable(cx));
            self.blink_on = false;
        }
        let show_caret = self.should_paint_caret(window, cx);
        let caret_opacity = self.caret_opacity(window, cx);
        let cursor_shape = self.effective_cursor_shape();
        // 闪烁淡入淡出窗口内需要连续帧（与光标动画同一套「按需续帧」约定：
        // 相位中间 `needs_repaint()` 为 false，静止即停、不空转）。
        if self.blink.read(cx).needs_repaint() {
            let view_id = cx.entity_id();
            window.on_next_frame(move |_, cx| cx.notify(view_id));
        }
        // 光标动画的**名义**度量：一律用基础正文视觉光标高，与行类型无关。
        // 标题/代码/表格行的真实行高各不相同，若把本行实际行高当动画度量，
        // 跨块移动会被误判成「布局变化」而瞬移（动画退化成跳变）。
        let base_font_size = style.base_text_style.font_size.to_pixels(window.rem_size());
        let body_line_height = window.pixel_snap(style.paragraph_line_height_px);
        let (base_caret_h, base_caret_y_offset) =
            visual_caret_metrics(base_font_size, body_line_height);
        let caret_metric_height = window.pixel_snap(base_caret_h);
        let base_caret_y_offset = window.pixel_snap(base_caret_y_offset);
        // 文档级宽度：本帧全宽（所有行脱离 780px 窄栏）。逐块「全宽」按钮在
        // 此状态下隐藏（见 mermaid 卡片 / 表格工具栏）。
        let wide_doc = self.wide_doc;

        // Fresh per-frame hit geometry (LiveLine::paint repopulates).
        self.row_layouts.clear();
        self.row_hits.clear();
        self.cell_hits.clear();
        self.row_targets.clear();
        // 本帧的输入法处理器与鼠标分发器注册权（LiveLine::paint 认领）。
        self.input_registered = false;
        self.mouse_registered = false;

        // Plan rows (cached on version+cursor+selection+focus). `Rc` clone:
        // no per-frame deep copy of the document's planned rows.
        let rows: Rc<Vec<Rc<PlannedRow>>> = self.planned_rows(focused);
        let last_line = rows.len().saturating_sub(1);
        let footnote_numbers = footnote_number_map(&rows, &self.buffer);
        let heading_numbers: HashMap<usize, String> = if self.heading_numbers {
            heading_number_map(&outline_entries(rows.as_slice()))
        } else {
            HashMap::new()
        };
        let entity = cx.entity();

        // ---- geometry (cached by text version; NOT rebuilt per frame) -----
        // Grouping, calibration buckets, ordered-list numbers and the mermaid
        // block list are pure functions of the text, so a scroll-only frame or
        // blink tick must not recompute them. `group_of_row` also makes the
        // visibility test O(1) instead of an O(rows) bitmap rebuild.
        let geometry: Rc<PlanGeometry> = self.planned_geometry.clone();
        let ginfo = &geometry.ginfo;

        // Row virtualization window, computed BEFORE per-row paint so
        // `code_runs` / `find_marks` / `paints` / `display_numbers` only pay
        // for the viewport (+ overscan). Small docs render everything.
        let text_version = self.buffer.text_version();
        let want_caret = self.scroll_to_cursor;
        let vw = self.virtual_window(
            &geometry,
            rows.len(),
            cursor.line,
            text_version,
            self.geometry_revision,
            want_caret,
        );
        let virtualized = vw.is_some();
        let (v_lo, v_hi, v_top_px, v_bot_px) =
            vw.unwrap_or((0, ginfo.len().saturating_sub(1), 0.0, 0.0));
        // Visibility is a group-membership test (O(1) per row) — no per-frame
        // `vec![false; rows.len()]` and no `position()` scan for the caret row.
        let is_visible = |pi: usize| -> bool {
            if !virtualized {
                return true;
            }
            geometry.row_in_window(pi, v_lo, v_hi)
        };
        // The caret's row must paint even when it sits just outside the window
        // (it is the scroll target and carries the caret).
        // `planned` has exactly one row per source line, in document order
        // (`plan_range` pushes `PlannedRow { line: i, .. }` for every `i`), so
        // the cursor's row index *is* its source line. Scanning all rows with
        // `position()` here made every caret frame O(document).
        let caret_row: Option<usize> = if virtualized && cursor.line < rows.len() {
            Some(cursor.line)
        } else {
            None
        };
        let row_visible = |pi: usize| -> bool { is_visible(pi) || caret_row == Some(pi) };

        // ---- per-row paint (runs + selection + caret) --------------------
        // (`row.plan` already carries callout tag-stripping from
        // `planned_rows`, shared with hit-testing.)
        //
        // Code rows highlight as whole blocks (one tree-sitter parse per
        // fence, split per line) so multi-line constructs keep their spans;
        // pre-compute the per-line runs here, keyed by source line.
        //
        // Only window groups are walked: off-screen fences skip tree-sitter
        // entirely, and the walk itself no longer touches every row.
        let mut code_runs: std::collections::HashMap<usize, Vec<TextRun>> =
            std::collections::HashMap::new();
        for gi in v_lo..=v_hi {
            let Some((code, lang)) = geometry.group_fence(gi) else {
                continue;
            };
            let base = row_base_style(&rows[code[0]].plan, &style);
            let src_lines: Vec<&str> = code
                .iter()
                .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                .collect();
            let per_line = self.hl.runs_for_block(lang, &src_lines, &base, &theme);
            for (pi, runs) in code.iter().copied().zip(per_line) {
                if is_visible(pi) {
                    code_runs.insert(rows[pi].line, runs);
                }
            }
        }
        // Find highlights: byte ranges → source lines → visible cols
        // (multi-line matches split per row, hidden-marker spans dropped).
        let find_marks: HashMap<usize, Vec<(usize, usize, bool)>> = {
            let mut marks: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
            let search = self.search_panel.as_ref().map(|p| p.read(cx));
            if let Some(matcher) = search.as_ref().and_then(|p| p.matcher()) {
                // Borrow the matcher's ranges instead of cloning the whole
                // match list on every frame while the find panel is open.
                let match_ranges = matcher.match_ranges();
                let current = matcher.current_ix();
                if !match_ranges.is_empty() {
                    let row_by_line: HashMap<usize, usize> = rows
                        .iter()
                        .enumerate()
                        .filter(|(pi, _)| row_visible(*pi))
                        .map(|(pi, r)| (r.line, pi))
                        .collect();
                    let lines = self.buffer.lines();
                    for (ix, range) in match_ranges.iter().enumerate() {
                        // O(log lines) offset → Pos instead of a linear scan per
                        // match (was O(matches × lines) per frame with the find
                        // panel open — the worst hidden hotspot on large docs).
                        let start = self.buffer.pos_of_offset(range.start);
                        let end = self.buffer.pos_of_offset(range.end);
                        for line in start.line..=end.line {
                            let Some(src) = lines.get(line) else {
                                continue;
                            };
                            let bs = if line == start.line {
                                byte_for_col(src, start.col)
                            } else {
                                0
                            };
                            let be = if line == end.line {
                                byte_for_col(src, end.col)
                            } else {
                                src.len()
                            };
                            if bs >= be {
                                continue;
                            }
                            let Some(pi) = row_by_line.get(&line) else {
                                continue;
                            };
                            if virtualized && !is_visible(*pi) {
                                continue;
                            }
                            let segs = &rows[*pi].plan.segs;
                            let (vs, ve) = (vis_for_src(segs, bs), vis_for_src(segs, be));
                            if vs < ve {
                                marks.entry(line).or_default().push((vs, ve, ix == current));
                            }
                        }
                    }
                }
            }
            marks
        };
        // Only viewport rows pay for runs/selection/caret shaping;
        // off-screen rows are skipped entirely (no per-row clones). The loop
        // walks the window's row range instead of every row in the document.
        let mut paints: HashMap<usize, RowPaint> = HashMap::new();
        let paint_rows: (usize, usize) = geometry
            .window_rows(v_lo, v_hi)
            .unwrap_or((0, rows.len().saturating_sub(1)));
        for pi in paint_rows.0..=paint_rows.1.min(rows.len().saturating_sub(1)) {
            let row = &rows[pi];
            if virtualized && !row_visible(pi) {
                continue;
            }
            let plan = &row.plan;
            let base = row_base_style(plan, &style);
            let mut runs = if let Some(block_runs) = code_runs.remove(&row.line) {
                block_runs
            } else {
                runs_for_row(plan, &base, &colors, &style, &self.hl, &theme)
            };
            if plan.revealed {
                match plan.kind {
                    RowKind::Math => {
                        runs = latex_source_runs(&plan.visible, &base, &colors);
                    }
                    RowKind::MathDelim { .. } => {
                        let mut dim = base.clone();
                        dim.color = colors.dim;
                        runs = vec![dim.to_run(plan.visible.len())];
                    }
                    _ => {}
                }
            }
            if matches!(row.plan.kind, RowKind::Task { checked: true, .. }) {
                runs = apply_task_done(runs, ui.text_muted, ui.text_muted.opacity(0.6));
            }
            // Selection overlay: source cols → bytes → visible bytes.
            let vsel = selection.and_then(|(s, e)| {
                let src_line = self.buffer.line(row.line)?;
                let line_len = src_line.chars().count();
                let (cs, ce, _) = line_selection(s, e, row.line, line_len)?;
                let bs = byte_for_col(src_line, cs);
                let be = byte_for_col(src_line, ce);
                Some((vis_for_src(&plan.segs, bs), vis_for_src(&plan.segs, be)))
            });
            runs = apply_selection(runs, plan.visible.len(), vsel, colors.selection);
            if let Some(marks) = find_marks.get(&row.line) {
                runs = apply_find_marks(
                    runs,
                    plan.visible.len(),
                    marks,
                    colors.find_bg,
                    colors.find_current,
                );
            }
            let caret_vis = if show_caret && cursor.line == row.line {
                let src_line = self.buffer.line(row.line).unwrap_or("");
                Some(vis_for_src(&plan.segs, byte_for_col(src_line, cursor.col)))
            } else {
                None
            };
            // Visual caret height = tight to this row's glyphs (1.25× font
            // size, clamped to line height) and vertically centered in the
            // row's rendered line box.
            let font_size = base.font_size.to_pixels(window.rem_size());
            let row_line_h = window.pixel_snap(
                base.line_height
                    .to_pixels(font_size.into(), window.rem_size()),
            );
            let (raw_caret_h, raw_caret_y_offset) = visual_caret_metrics(font_size, row_line_h);
            let caret_h = window.pixel_snap(raw_caret_h);
            let caret_y_offset = window.pixel_snap(raw_caret_y_offset);
            let (caret_block_width, caret_block_text) = if caret_vis.is_some() {
                let src_line = self.buffer.line(row.line).unwrap_or("");
                let ch = src_line.chars().nth(cursor.col);
                Self::caret_block_for(cursor_shape, ch, &base, font_size, caret_h, window, cx)
            } else {
                (CURSOR_WIDTH, None)
            };
            // Stash paint for the windowed grouping pass below.
            paints.insert(
                pi,
                RowPaint {
                    runs,
                    caret_vis,
                    caret_h,
                    caret_y_offset,
                    caret_block_width,
                    caret_block_text,
                },
            );
        }
        // Ordered display numbers come from the cached geometry (computed
        // once per text version, in document order — counters must see every
        // preceding list item to number correctly). The per-frame cost is a
        // `Vec<Option<u64>>` lookup instead of a scan from line 0.
        let display_numbers = &geometry.display_numbers;
        // `row_els` index of the element containing the caret's source line.
        // Used only as the *fallback* scroll target when the caret row's own
        // rect is unknown (see `scroll_caret_row_into_view`); the precise path
        // never scrolls by element, because that mis-handles tall containers.
        let mut caret_el_ix: Option<usize> = None;
        let mut row_els: Vec<gpui::AnyElement> = Vec::new();
        // 「全宽」块的下标：这些行元素要脱离 780px 阅读窄栏、占满编辑器宽度。
        // 下标是 `row_els` 内的下标，与「滚动列的子元素」一一对应（顶部占位
        // 已经先 push 进 `row_els`，所以下标无需再加偏移）。
        let mut wide_rows: HashSet<usize> = HashSet::new();
        // Table rows get their own full-width wrapper (px_8, or px_4 in
        // full-width document mode) so tables can bleed into the side margins.
        let mut table_rows: HashSet<usize> = HashSet::new();
        // The first row element's LiveLine also carries the dead-zone drag
        // fallback (exactly one handler per frame); the closure consumes
        // the flag so call sites stay unchanged.
        let mut first_row_el = true;
        // `render_line` needs lots of context: build rows inline via closure.
        let mut live_line = |pi: usize,
                             paints: &mut HashMap<usize, RowPaint>,
                             entity: &Entity<Self>,
                             colors: &LiveColors|
         -> LiveLine {
            let drag_fallback = first_row_el;
            first_row_el = false;
            // Each visible row is built exactly once; move its paint data out
            // instead of deep-cloning the run vector into the element (and
            // `LiveLine::request_layout` takes it from there into StyledText).
            let mut paint = paints.remove(&pi).expect("visible row must have paint");
            let plan = &rows[pi].plan;
            LiveLine::new(
                ("live-line", rows[pi].line),
                plan.visible.clone(),
                std::mem::take(&mut paint.runs),
                rows[pi].line,
                entity.clone(),
                matches!(rows[pi].plan.kind, RowKind::Task { .. }),
                paint.caret_vis,
                colors.caret,
                CURSOR_WIDTH,
                paint.caret_h,
            )
            .with_drag_fallback(drag_fallback)
            .with_caret_shape(cursor_shape)
            .with_caret_block(paint.caret_block_width, paint.caret_block_text.take())
            .with_caret_opacity(caret_opacity)
            .with_caret_metric_height(caret_metric_height)
            .with_caret_y_offset(paint.caret_y_offset)
        };

        if virtualized && v_top_px > 0.0 {
            row_els.push(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(v_top_px))
                    .into_any_element(),
            );
        }

        // ---- mermaid pass1：只对**视口内**的 mermaid 块 ensure 渲染缓存
        // （后台 + 200ms 防抖），随后推进缓存帧。
        //
        // 曾经这里是全量的（含视口外），理由是「回退图按文档序对齐，只扫
        // 视口会在滑动时错位」。但全量的代价极大：一张图的栅格纹理最多
        // 约 16 MB（gpui 还按 2× 放大成面积 4 倍），一篇 16 张图的文档就是
        // 一两百 MB 常驻——用户看到的「打开大 md 内存暴涨、关掉也不回落」
        // 就是它。回退图已改成按**块 id** 对齐（`prev_block_images`），
        // 所以这里可以安全地只扫可见块。
        {
            let mm_colors = MermaidColors::resolve(&theme);
            self.mermaid.begin_frame(mm_colors.fingerprint());
            for block in &geometry.mermaid_blocks {
                if !mermaid_block_in_window(&geometry, block, virtualized.then_some((v_lo, v_hi))) {
                    continue;
                }
                self.mermaid
                    .ensure(block.block_id, &block.source, &mm_colors, cx);
            }
            self.mermaid
                .end_frame(|id| geometry.mermaid_source(id).is_some());
        }
        // 横向滚动条（表格 / 图）与纵向滚动条的状态帧：`slot` 记录本帧用到的
        // 块，`end_frame` 淘汰其余（删块后不留垃圾）。
        self.h_scroll.begin_frame();
        let v_state = self
            .v_scroll
            .get_or_insert_with(|| cx.new(|_| ScrollBarState::default()))
            .clone();
        let mut window_counts: Vec<usize> = Vec::new();
        // Virtualized frames only build the window's groups. Walking
        // `0..group_count()` and skipping the rest made every frame O(groups)
        // (≈6.7k iterations at 20k lines) even when the window did not move.
        let group_count = geometry.group_count();
        let (group_lo, group_hi) = if virtualized {
            (
                v_lo.min(group_count),
                v_hi.saturating_add(1).min(group_count),
            )
        } else {
            (0, group_count)
        };
        let fold_ranges = heading_fold_ranges(&rows);
        let hidden_ranges = folded_hidden_ranges(&fold_ranges, &self.folded_headings);
        for gi in group_lo..group_hi {
            if !hidden_ranges.is_empty()
                && let Some(&(_, _, (g_first, _))) = ginfo.get(gi)
                && is_line_folded(&hidden_ranges, g_first)
            {
                window_counts.push(0);
                continue;
            }
            let Some(group) = geometry.group_at(gi) else {
                continue;
            };
            let els_before = row_els.len();
            match group {
                Group::One(pi) => {
                    let pi = *pi;
                    let row = &rows[pi];
                    let is_first = row.line == 0;
                    let is_last = row.line == last_line;
                    // Ordered display numbers sequence like the preview
                    // (windowed; see display_numbers).
                    let display_number = display_numbers.get(pi).copied().flatten();
                    let el: gpui::AnyElement = match &row.plan.kind {
                        RowKind::Blank => {
                            // Blanks have no text hitbox: explicit click moves
                            // the cursor here. The cursor line also paints the
                            // caret inside an (empty) LiveLine.
                            let line = row.line;
                            // 空行收紧到约 0.65× 正文行高（不小于视觉光标高），配合段落
                            // `my_1` 使标准 `\n\n` 分段总间距落在 ~24px 左右而非 50px。
                            let blank_h = window
                                .pixel_snap((body_line_height * 0.65).max(caret_metric_height));
                            let blank = div()
                                .id(("live-blank", line))
                                .debug_selector(|| "live-blank-row".into())
                                .w_full()
                                .h(blank_h)
                                // The scroll column is a fixed-height flex
                                // container: without shrink-0 a blank row's
                                // fixed 26px collapses to 0 on any doc taller
                                // than the viewport (unclickable + caret
                                // overlap). Every row element needs this.
                                .flex_shrink_0()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _e, window, cx| {
                                        window.focus(&this.focus, cx);
                                        // Col clamps to the line end, like
                                        // guise's hit() (whitespace-only
                                        // lines land at their end, not col 0).
                                        this.edit_no_scroll(cx, |m| {
                                            m.move_to(line, usize::MAX, false)
                                        });
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            if paints.get(&pi).is_some_and(|p| p.caret_vis.is_some()) {
                                blank
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                blank.into_any_element()
                            }
                        }
                        RowKind::Rule => {
                            let base_font = f32::from(style.base_font_size_px);
                            let rule_h = MarkdownStyle::rule_thickness(base_font);
                            let rule_margin = MarkdownStyle::rule_spacing(base_font);
                            if row.plan.revealed {
                                let mut d = div()
                                    .h(px(rule_h))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(live_line(pi, &mut paints, &entity, &colors));
                                if !is_first {
                                    d = d.mt(px(rule_margin));
                                }
                                if !is_last {
                                    d = d.mb(px(rule_margin));
                                }
                                d.into_any_element()
                            } else {
                                // Winc §Rule: `0.25 × body` thick bar, outer
                                // margins `1.5 × body`, border color (square
                                // ends, full body width).
                                let line = row.line;
                                let mut d = div()
                                    .id(("live-rule", line))
                                    .flex_shrink_0()
                                    .h(px(rule_h))
                                    .w_full()
                                    .bg(colors.rule)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    );
                                if !is_first {
                                    d = d.mt(px(rule_margin));
                                }
                                if !is_last {
                                    d = d.mb(px(rule_margin));
                                }
                                d.into_any_element()
                            }
                        }
                        RowKind::Heading(level) => {
                            let level = *level;
                            let mut head = match level {
                                1 => div().mt_7().mb_2().pb_2(),
                                2 => div().mt_6().mb_2().pb_2(),
                                3 => div().mt_5().mb_1(),
                                4 => div().mt_4().mb_1(),
                                _ => div().mt_3().mb_1(),
                            };
                            if is_first {
                                head = head.mt_0();
                            }
                            if is_last {
                                head = head.mb_0();
                            }
                            head = head
                                .relative()
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .items_start()
                                .group("heading");
                            head.style().refine(&style.heading);
                            if let Some(r) = style
                                .heading_level_styles
                                .get(level as usize - 1)
                                .cloned()
                                .flatten()
                            {
                                head.style().refine(&gpui::StyleRefinement {
                                    text: r,
                                    ..Default::default()
                                });
                            }
                            if level <= 2
                                && let Some(color) = style.heading_border_color
                            {
                                head = head.border_b_1().border_color(color);
                            }
                            let h_line = row.line;
                            let end_line = fold_ranges
                                .get(&h_line)
                                .copied()
                                .unwrap_or(h_line + 1);
                            let hidden_count = end_line.saturating_sub(h_line + 1);
                            let is_folded = self.folded_headings.contains(&h_line);
                            if hidden_count > 0 {
                                let mut chevron = div()
                                    .id(("live-heading-fold", h_line))
                                    .absolute()
                                    .left(px(-22.))
                                    .top(px(4.))
                                    .w(px(18.))
                                    .h(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .text_size(px(13.))
                                    .text_color(if is_folded {
                                        colors.accent
                                    } else {
                                        ui.text_muted.opacity(0.65)
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(ui.tab_hover_background))
                                    .child(if is_folded { "▸" } else { "▾" })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, _w, cx| {
                                            this.toggle_heading_fold(h_line, cx);
                                            cx.stop_propagation();
                                        }),
                                    );
                                if !is_folded {
                                    chevron = chevron
                                        .invisible()
                                        .group_hover("heading", |s| s.visible());
                                }
                                head = head.child(chevron);
                            }
                            if let Some(num) = heading_numbers.get(&row.line) {
                                head = head.child(
                                    div()
                                        .flex_shrink_0()
                                        .mr_1()
                                        .text_color(ui.text_muted.opacity(0.75))
                                        .child(num.to_string()),
                                );
                            }
                            let anchor = div()
                                .ml_2()
                                .flex_shrink_0()
                                .text_size(px(13.))
                                .text_color(ui.text_muted.opacity(0.35))
                                .invisible()
                                .group_hover("heading", |s| s.visible())
                                .child("#")
                                .into_any_element();
                            let src = self.buffer.line(row.line).unwrap_or("");
                            let h_font = f32::from(style.base_font_size_px)
                                * match level {
                                    1 => 1.85,
                                    2 => 1.5,
                                    3 => 1.25,
                                    4 => 1.1,
                                    _ => 1.0,
                                };
                            let use_rich = has_rich_inline_runs(&row.plan)
                                && row.line != cursor.line
                                && !find_marks.contains_key(&row.line)
                                && !selection
                                    .is_some_and(|(s, e)| row.line >= s.line && row.line <= e.line);
                            let inner: gpui::AnyElement = match (!row.plan.revealed)
                                .then(|| parse_image_line_multi(src))
                                .flatten()
                            {
                                Some(images) => self.image_strip(&images, row.line, cx),
                                None if use_rich => render_rich_inline_row(
                                    row,
                                    src,
                                    h_font,
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ),
                                None => {
                                    live_line(pi, &mut paints, &entity, &colors).into_any_element()
                                }
                            };
                            head = head.child(div().flex_1().min_w_0().child(inner));
                            if is_folded && hidden_count > 0 {
                                head = head.child(
                                    div()
                                        .id(("live-heading-fold-pill", h_line))
                                        .ml_2()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .flex_shrink_0()
                                        .rounded(px(4.))
                                        .bg(colors.accent.opacity(0.12))
                                        .text_size(px(11.))
                                        .text_color(colors.accent)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.accent.opacity(0.2)))
                                        .child(format!("··· {hidden_count} 行"))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, _w, cx| {
                                                this.toggle_heading_fold(h_line, cx);
                                                cx.stop_propagation();
                                            }),
                                        ),
                                );
                            }
                            head.child(anchor).into_any_element()
                        }
                        RowKind::Bullet { cols }
                        | RowKind::Ordered { cols, .. }
                        | RowKind::Task { cols, .. } => {
                            // Preview parity: nesting indent 24px per level,
                            // item row flex/gap/mb/lh, preview-exact gutters.
                            let depth = cols / 2;
                            let indent = px(depth as f32 * 24.0);
                            let gutter: gpui::AnyElement = match &row.plan.kind {
                                RowKind::Task { checked, .. } => {
                                    let checked = *checked;
                                    let line = row.line;
                                    let box_el = if checked {
                                        div()
                                            .size(px(16.))
                                            .rounded(px(4.))
                                            .debug_selector(|| "md-list-task-box".to_string())
                                            .bg(colors.success)
                                            .border_1()
                                            .border_color(colors.success)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                svg()
                                                    .size(px(10.))
                                                    .text_color(gpui::white())
                                                    .path(Icon::Check.path()),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .size(px(16.))
                                            .rounded(px(4.))
                                            .debug_selector(|| "md-list-task-box".to_string())
                                            .border_1()
                                            .border_color(ui.text_muted.opacity(0.35))
                                            .bg(gpui::transparent_black())
                                            .into_any_element()
                                    };
                                    div()
                                        .id(("live-task", line))
                                        .w(px(22.))
                                        .h(body_line_height)
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(div().child(box_el).on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, _w, cx| {
                                                this.toggle_task_at(line, cx);
                                                cx.stop_propagation();
                                            }),
                                        ))
                                        .into_any_element()
                                }
                                RowKind::Ordered { number, .. } => {
                                    let n = display_number.unwrap_or(*number);
                                    div()
                                        .w(px(24.))
                                        .flex()
                                        .justify_end()
                                        .flex_shrink_0()
                                        .text_size(px(
                                            (f32::from(base_font_size) * (14.0 / 15.0)).max(10.0),
                                        ))
                                        .font_weight(gpui::FontWeight(500.))
                                        .pr(px(4.))
                                        .child(format!("{n}."))
                                        .text_color(ui.text_muted)
                                        .into_any_element()
                                }
                                _ => list_bullet(body_line_height, base_font_size, ui.accent)
                                    .into_any_element(),
                            };
                            let mut item = div()
                                .flex()
                                .flex_row()
                                .flex_shrink_0()
                                .items_start()
                                .gap_1()
                                .w_full()
                                .mb_1()
                                .line_height(style.paragraph_line_height_value())
                                .pl(indent);
                            if is_first {
                                item = item.mt_2();
                            }
                            // 图片独占列表项时渲染成卡片（预览同款）；否则
                            // 照常渲染文本行。`- ![](a.png)` 在预览里有图，
                            // 实时编辑不能只画一个 `![](…)` 文本。
                            let src_line = self.buffer.line(row.line).unwrap_or("");
                            let use_rich = has_rich_inline_runs(&row.plan)
                                && row.line != cursor.line
                                && !find_marks.contains_key(&row.line)
                                && !selection
                                    .is_some_and(|(s, e)| row.line >= s.line && row.line <= e.line);
                            let body: gpui::AnyElement = match (!row.plan.revealed)
                                .then(|| parse_image_line_multi(src_line))
                                .flatten()
                            {
                                Some(images) => self.image_strip(&images, row.line, cx),
                                None if use_rich => render_rich_inline_row(
                                    row,
                                    src_line,
                                    f32::from(style.base_font_size_px),
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ),
                                None => {
                                    live_line(pi, &mut paints, &entity, &colors).into_any_element()
                                }
                            };
                            item.child(gutter)
                                .child(div().flex_1().w_0().min_w_0().child(body))
                                .into_any_element()
                        }
                        RowKind::Quote { .. } => {
                            // Single quote lines are grouped above; unreachable.
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                        RowKind::Setext => {
                            // A setext underline (`===`/`---` under a heading
                            // line): the preview consumes it into the heading,
                            // so in rendered mode it is a small gap whose
                            // click targets the line; revealed, it shows the
                            // raw marker for editing.
                            if row.plan.revealed {
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let line = row.line;
                                div()
                                    .id(("live-setext", line))
                                    .flex_shrink_0()
                                    .w_full()
                                    .h(px(8.))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .into_any_element()
                            }
                        }
                        RowKind::Math => {
                            // 显示公式：非 reveal 态渲染结构化 TeX 子集排版
                            // （分数/根号/上下标/希腊字母）；光标进入整块时
                            // reveal 显示可编辑源码。
                            if row.plan.revealed {
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_center()
                                    .my_2()
                                    .line_height(style.paragraph_line_height_value())
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let tex = match &row.block {
                                    Block::Math { start, end } => self
                                        .buffer
                                        .line(row.line)
                                        .and_then(|l| l.get(*start..*end))
                                        .unwrap_or(""),
                                    _ => "",
                                };
                                let base_font = f32::from(style.base_font_size_px);
                                let vp_w = {
                                    let w = f32::from(self.scroll.bounds().size.width);
                                    if w > 1.0 {
                                        w
                                    } else {
                                        f32::from(window.viewport_size().width)
                                    }
                                };
                                let avail_w = if self.wide_doc {
                                    (vp_w - 32.0).max(1.0)
                                } else {
                                    (vp_w.min(780.0) - 64.0).max(1.0)
                                };
                                let body = math_formula_el(
                                    tex,
                                    base_font,
                                    avail_w,
                                    &colors,
                                    theme.ui.error,
                                    window,
                                );
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_center()
                                    .items_center()
                                    .my(px(base_font * 0.5))
                                    .text_color(colors.text)
                                    .child(body)
                                    .into_any_element()
                            }
                        }
                        RowKind::MathDelim { .. } => {
                            // A hidden `$$` delimiter: revealed it shows the
                            // raw marker; otherwise a small click gap
                            // (Setext parity) that targets the line.
                            if row.plan.revealed {
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let line = row.line;
                                div()
                                    .id(("live-math", line))
                                    .flex_shrink_0()
                                    .w_full()
                                    .h(px(8.))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .into_any_element()
                            }
                        }
                        RowKind::Code { .. }
                        | RowKind::Fence { .. }
                        | RowKind::Table
                        | RowKind::FrontMatter
                        | RowKind::Html => {
                            // Ungrouped source-only rows (revealed blocks,
                            // lone fences, frontmatter, html): plain mono lines.
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                        RowKind::FootnoteDef => {
                            let line = row.line;
                            let label = match &row.block {
                                Block::FootnoteDef {
                                    label_start,
                                    label_end,
                                    ..
                                } => self
                                    .buffer
                                    .line(line)
                                    .and_then(|s| s.get(*label_start..*label_end))
                                    .map(str::to_string)
                                    .unwrap_or_default(),
                                _ => String::new(),
                            };
                            let number = footnote_numbers.get(&inline::norm_label(&label)).copied();
                            let revealed = row.plan.revealed;
                            let body = live_line(pi, &mut paints, &entity, &colors);
                            let mut row_el = div()
                                .id(("live-footnote-def", line))
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .items_start()
                                .gap_1()
                                .py(px(2.));
                            if !revealed && let Some(n) = number {
                                row_el = row_el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .mt(px(2.))
                                        .rounded(px(4.))
                                        .bg(colors.accent.opacity(0.12))
                                        .text_size(px(12.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors.accent)
                                        .child(format!("[{n}]")),
                                );
                            }
                            row_el
                                .child(div().flex_1().min_w_0().child(body))
                                .child(
                                    div()
                                        .id(("live-footnote-back", line))
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .rounded(px(4.))
                                        .text_size(px(13.))
                                        .text_color(colors.accent.opacity(0.8))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(ui.tab_hover_background))
                                        .child("↩")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, window, cx| {
                                                window.focus(&this.focus, cx);
                                                this.jump_to_footnote_ref(&label, cx);
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                                .into_any_element()
                        }
                        RowKind::Paragraph => {
                            // Paragraphs are grouped above; unreachable
                            // (kept as a defensive plain row).
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                    };
                    if row.line == cursor.line {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((row.line, row.line));
                    row_els.push(el);
                }
                Group::Fence {
                    open,
                    code,
                    close,
                    lang,
                } => {
                    // Only the fence LINES flip the card to source mode (the
                    // cursor sitting on ```). Code lines stay rendered in
                    // the card while editing them — Obsidian behavior — so
                    // clicking into code never un-renders it.
                    //
                    // mermaid 例外（严格 tab-only）：光标停在围栏行**不再**翻
                    // 源码 —— 否则「光标路过」就等于自动显示源码/可编辑，违背
                    // 「只能点『源码』tab 才能编辑」。只保留全文档源码模式
                    //（`Cmd+/`，plan_document 会把所有行 revealed）这条用户显式
                    // 通道。
                    let is_mermaid = lang
                        .as_deref()
                        .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"));
                    let fence_revealed =
                        rows[*open].plan.revealed || close.is_some_and(|c| rows[c].plan.revealed);
                    let revealed = fence_revealed && (!is_mermaid || self.show_source);
                    let block_id = rows[*open].line;
                    if revealed || code.is_empty() {
                        // Source editing mode: mono lines, fences visible.
                        // One horizontal scroll container per block so long
                        // Nowrap lines scroll instead of being clipped
                        // (preview parity: its code card scrolls too).
                        let mut idxs = vec![*open];
                        idxs.extend(code.iter().cloned());
                        idxs.extend(close.iter().cloned());
                        let mut src = div()
                            .id(("live-code-src", block_id))
                            .flex_shrink_0()
                            .overflow_x_scroll();
                        for &pi in &idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        let last_idx = *idxs.last().unwrap();
                        self.row_targets
                            .push((rows[*open].line, rows[last_idx].line));
                        row_els.push(src.into_any_element());
                        window_counts.push(row_els.len() - els_before);
                        continue;
                    }
                    // Preview-parity code card (fences hidden, like preview).
                    let is_first = rows[*open].line == 0;
                    let is_last = close.is_some_and(|c| rows[c].line == last_line);
                    // ---- mermaid：预览/源码切换（唯一的状态改变入口） -------
                    let showing_code = is_mermaid && self.mermaid.is_showing_code(block_id);
                    // The mermaid source is cached in the geometry (rebuilt on
                    // text change only) — no per-frame join of the code lines.
                    // Non-mermaid fences never need the joined text unless the
                    // copy button is clicked, so it is built lazily below.
                    let mm_body = if is_mermaid {
                        geometry
                            .mermaid_source(block_id)
                            .map(|src| self.mermaid.body(src))
                    } else {
                        None
                    };
                    // 图模式且真的画出了图 → 卡体画图；其余（回退源码 /
                    // 源码 tab / 渲染中无旧图）都画源码行。
                    let show_image =
                        !showing_code && matches!(&mm_body, Some(MermaidBody::Image { .. }));
                    // 「全宽」：图卡片脱离 780px 窄栏。结构图（flowchart 等）
                    // 在窄栏里被压到 640px 上限，节点文字挤成一团 —— 全宽让图
                    // 用满编辑器宽度（**只缩不放**，见下），横向滚动再兜底超宽图。
                    let wide = self.block_is_wide(block_id);
                    // 缩放：`None` = 没按过 `+`/`−`，按「适配宽度」展示。
                    let zoom = self.mermaid.zoom(block_id);
                    // 百分比标签显示**实际显示**的倍率：没设过显式倍率时，展示
                    // 是「适配宽度」（或阅读态 640 上限），其等效倍率就是标签值，
                    // 否则用户看到的数字会与图的实际大小不符。
                    let zoom_pct = zoom_label(zoom.unwrap_or_else(|| {
                        if show_image {
                            self.mermaid_display_scale(block_id, wide)
                        } else {
                            1.0
                        }
                    }));
                    let (mm_h_state, mm_h_handle) = if show_image {
                        let (s, h) = self.h_scroll.slot(block_id, cx);
                        (Some(s), Some(h))
                    } else {
                        (None, None)
                    };
                    let mut outer = div()
                        .group("live-code")
                        .relative()
                        .w_full()
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .overflow_hidden();
                    outer.style().refine(&style.code_block);
                    if is_first {
                        outer.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                top: Some(gpui::Length::Definite(px(0.).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    if is_last {
                        outer.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                bottom: Some(gpui::Length::Definite(px(0.).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    let wrap = !is_mermaid && self.code_wrap_blocks.contains(&block_id);
                    let line_numbers = !is_mermaid && self.code_line_numbers.contains(&block_id);
                    let mut inner = if show_image {
                        // 图体：图片保持自然尺寸，视口装不下时左右滚动查看。
                        // gpui 的滚轮在「只开 x 轴」时会把纵向增量喂给 x 轴，
                        // 所以限制到实际轴（纵向继续冒泡给文档滚动）。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                    } else if is_mermaid {
                        // mermaid 源码同样限制到 x 轴：纵向滚动不该被卡片截胡。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap()
                    } else if wrap {
                        // 自动换行：不再开横向滚动，行内文本按可用宽度折行。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .w_full()
                            .whitespace_normal()
                    } else {
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            // Preview parity: the read-only card scrolls long
                            // Nowrap lines horizontally instead of clipping them.
                            .overflow_x_scroll()
                            // 与上面两个分支一致：必须限制到 x 轴。gpui 的滚动
                            // 监听在「只开 x 轴且未限制轴」时会把纵向增量喂给 x
                            // 轴；本容器没有横向溢出能力时，这次「消费」什么也
                            // 滚不动，但事件已不再冒泡到文档——于是触控板横向
                            // 滑动（自带 y 分量）会把文档纵向滚走。
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap()
                    };
                    if lang.is_some() {
                        inner = inner.pt(px(24.0));
                    }
                    if let Some(h_handle) = &mm_h_handle {
                        inner = inner.track_scroll(h_handle);
                    }
                    if show_image {
                        if let Some(MermaidBody::Image { image, pending }) = &mm_body {
                            let (nat_w, nat_h) = image.natural_size();
                            // 展示尺寸：
                            // - 有显式缩放 → 自然尺寸 × 倍率（100% = 自然尺寸）；
                            // - 无显式缩放 → 全宽时**适配卡片宽度**（图占据整个
                            //   宽度，既不溢出也不放大到自然尺寸）；否则沿用阅读
                            //   态尺寸（最多 640）。
                            //
                            // 视口宽取滚动句柄的实测值（gpui 在 prepaint 回填，
                            // 与 `max_offset` 同源）：宽度只在窗口 resize 时变，
                            // 一帧滞后看不出来；首帧为 0 → 回退阅读尺寸，下一帧
                            // 收敛。
                            let (dw, dh) = match zoom {
                                Some(z) => zoomed_size((nat_w, nat_h), z),
                                None if wide => match self.mermaid_viewport_w(block_id) {
                                    Some(vp) => image.fit_width(vp),
                                    None => image.display_size(),
                                },
                                None => image.display_size(),
                            };
                            let fig_box = div()
                                .w(px(dw))
                                .h(px(dh))
                                .flex_shrink_0()
                                .child(image.render_element(dw, dh));
                            // 重渲染中：旧图继续显示 + 呼吸提示（不闪回源码）。
                            let fig = if *pending {
                                fig_box
                                    .with_animation(
                                        ("live-mm-pulse", block_id),
                                        Animation::new(Duration::from_millis(1600))
                                            .repeat()
                                            .with_easing(gpui::pulsating_between(0.45, 1.0)),
                                        |el, delta| el.opacity(delta),
                                    )
                                    .into_any_element()
                            } else {
                                fig_box.into_any_element()
                            };
                            // 图比视口窄时居中；比视口宽时 `min_w` 顶开内容宽度
                            //（`justify_center` 在溢出时自然退化为从左开始 ——
                            //  flex 的居中只在有剩余空间时生效），滚动才有意义。
                            inner = inner.child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .min_w(px(dw))
                                    .justify_center()
                                    .child(fig),
                            );
                        }
                    } else if line_numbers || wrap {
                        let digits = code.len().max(1).to_string().len();
                        let gutter_w = digits as f32 * 7.5 + 16.0;
                        for (li, pi) in code.iter().enumerate() {
                            let code_el = live_line(*pi, &mut paints, &entity, &colors);
                            if line_numbers {
                                let line_box = if wrap {
                                    div().flex_1().min_w_0().whitespace_normal().child(code_el)
                                } else {
                                    div().flex_shrink_0().whitespace_nowrap().child(code_el)
                                };
                                let mut row = div().flex().flex_row().items_start();
                                if wrap {
                                    row = row.w_full().flex_shrink_0();
                                } else {
                                    row = row.flex_shrink_0();
                                }
                                inner = inner.child(
                                    row.child(
                                        div()
                                            .w(px(gutter_w))
                                            .flex_shrink_0()
                                            .pr(px(8.0))
                                            .pt(px(1.5))
                                            .text_align(TextAlign::Right)
                                            .text_size(px(12.0))
                                            .line_height(rems(1.6))
                                            .text_color(ui.text_muted.opacity(0.55))
                                            .child(format!("{}", li + 1)),
                                    )
                                    .child(line_box),
                                );
                            } else {
                                inner =
                                    inner.child(div().w_full().whitespace_normal().child(code_el));
                            }
                        }
                    } else {
                        for pi in code {
                            inner = inner.child(live_line(*pi, &mut paints, &entity, &colors));
                        }
                    }
                    let mut card = outer.child(inner);
                    if is_mermaid {
                        // 测试探针：mermaid 卡片当前态。`live-mm-graph` 只在
                        // **真的画着图**（含重渲染中的旧图）时出现，渲染中/失败
                        // 回退源码时是 `live-mm-source` —— 与禁区判定同源，
                        // 避免测试靠 tab 状态猜渲染结果。
                        let is_image = show_image;
                        card = card.debug_selector(move || {
                            if is_image {
                                "live-mm-graph".into()
                            } else {
                                "live-mm-source".into()
                            }
                        });
                    }
                    if !is_mermaid && let Some(lang) = lang {
                        let lang_ent = entity.clone();
                        let current = Some(lang.to_string());
                        card = card.child(
                            div()
                                .id(("live-code-lang-btn", block_id))
                                .debug_selector(|| "live-code-lang".into())
                                .cursor_pointer()
                                .absolute()
                                .top(px(9.0))
                                .left(px(10.0))
                                .hover(|s| s.opacity(0.85))
                                .child(
                                    card_pill(ui.text.opacity(0.05), ui.text_muted)
                                        .child(format!("{} ▾", lang.to_uppercase())),
                                )
                                .on_click(move |event: &ClickEvent, window, cx: &mut gpui::App| {
                                    let position = match event {
                                        ClickEvent::Mouse(e) => e.down.position,
                                        _ => return,
                                    };
                                    let current = current.clone();
                                    lang_ent.update(cx, |v, cx| {
                                        v.open_code_lang_menu(
                                            position, block_id, current, window, cx,
                                        )
                                    });
                                })
                                .into_any_element(),
                        );
                    }
                    let is_copied = self.copied_code_blocks.contains(&block_id);
                    let view_ent = entity.clone();
                    let copy_btn = div()
                        .id(("live-copy", block_id))
                        .debug_selector(|| "live-copy".into())
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .invisible()
                        .group_hover("live-code", |s| s.visible())
                        .child(if is_copied {
                            svg()
                                .size(px(16.0))
                                .text_color(ui.success)
                                .path(Icon::Check.path())
                        } else {
                            svg()
                                .size(px(16.0))
                                .text_color(ui.text_muted)
                                .path(Icon::Copy.path())
                        })
                        .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                            // The joined text is only needed when the button is
                            // actually pressed, so read it then (no per-frame
                            // join of every code block).
                            view_ent.update(cx, |v, cx| {
                                let text = v.code_block_source(block_id);
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                v.mark_code_block_copied(block_id, cx)
                            });
                        })
                        .into_any_element();
                    if is_mermaid {
                        // 「预览」「源码」两个独立圆角矩形按钮，贴左上角
                        //（原语言徽章的位置），中间留一点间隔。tab 是图/源码
                        // 的唯一切换入口；复制按钮仍独占右上角、组级 hover。
                        //
                        // 垂直对齐：复制按钮 = top 6 + py 4 + 16px 图标 → 中心
                        // 18px；这里 top 9 + 高度 18（py 2 + 行高 14）→ 中心也是
                        // 18px，两者文字/图标落在同一条水平线上。
                        let tab_btn = |label: &'static str,
                                       active: bool,
                                       id: (&'static str, usize),
                                       sel: &'static str,
                                       to_source: bool,
                                       ent: Entity<Self>| {
                            card_pill(
                                if active {
                                    ui.text.opacity(0.12)
                                } else {
                                    ui.text.opacity(0.05)
                                },
                                if active { ui.text } else { ui.text_muted },
                            )
                            .id(id)
                            .debug_selector(move || sel.to_string())
                            .cursor_pointer()
                            .child(label)
                            .on_click(
                                move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                    ent.update(cx, |v, cx| {
                                        v.set_mermaid_showing_code(block_id, to_source, cx)
                                    });
                                },
                            )
                        };
                        card = card.child(
                            div()
                                .absolute()
                                .top(px(9.0))
                                .left(px(10.0))
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(tab_btn(
                                    "预览",
                                    !showing_code,
                                    ("live-mm-tab-graph", block_id),
                                    "live-mm-tab-graph",
                                    false,
                                    entity.clone(),
                                ))
                                .child(tab_btn(
                                    "源码",
                                    showing_code,
                                    ("live-mm-tab-src", block_id),
                                    "live-mm-tab-src",
                                    true,
                                    entity.clone(),
                                ))
                                // 「全宽」：图卡片撑满编辑器宽度。结构图在
                                // 780px 窄栏里被压到 640px 上限，节点文字挤成
                                // 一团；全宽让图用满可用宽度，超宽图再横向滚动。
                                // 文档级全宽（状态条「全宽」芯片）时该按钮没有
                                // 可切换的效果（已全宽），隐藏；按块状态保留，
                                // 切回标宽后原样恢复。
                                .when(!wide_doc, |bar| {
                                    bar.child({
                                        let wide_ent = entity.clone();
                                        div()
                                            .id(("live-mm-tab-wide", block_id))
                                            .debug_selector(|| "live-mm-tab-wide".into())
                                            .px(px(9.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .bg(if wide {
                                                ui.accent.opacity(0.18)
                                            } else {
                                                ui.text.opacity(0.05)
                                            })
                                            .text_size(px(10.0))
                                            .line_height(px(14.0))
                                            .font_weight(gpui::FontWeight(600.))
                                            .text_color(if wide {
                                                ui.accent
                                            } else {
                                                ui.text_muted
                                            })
                                            .child(if wide { "全宽 ✓" } else { "全宽" })
                                            .on_click(
                                                move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                    wide_ent.update(cx, |v, cx| {
                                                        v.toggle_wide_block(block_id, cx)
                                                    });
                                                },
                                            )
                                    })
                                })
                                // 缩放：`−` / 百分比（点=还原默认展示）/ `+`。
                                // 没按过时标签显示**当前实际**的显示倍率
                                // （适配宽度 / 阅读尺寸），不是 100%。
                                .child({
                                    let zoom_ent = entity.clone();
                                    let step = |glyph: &'static str,
                                                action: MermaidZoom,
                                                sel: &'static str| {
                                        let ent = zoom_ent.clone();
                                        div()
                                            .id(SharedString::from(format!(
                                                "live-mm-zoom-{sel}-{block_id}"
                                            )))
                                            .debug_selector(move || sel.to_string())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .bg(ui.text.opacity(0.05))
                                            .text_size(px(10.0))
                                            .line_height(px(14.0))
                                            .font_weight(gpui::FontWeight(600.))
                                            .text_color(ui.text_muted)
                                            .hover(|s| {
                                                s.bg(ui.text.opacity(0.12)).text_color(ui.text)
                                            })
                                            .child(glyph)
                                            .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                ent.update(cx, |v, cx| {
                                                    v.mermaid_zoom_by(block_id, action, cx)
                                                });
                                            })
                                    };
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(3.0))
                                        .child(step("−", MermaidZoom::Out, "live-mm-zoom-out"))
                                        .child({
                                            let ent = zoom_ent.clone();
                                            div()
                                                .id(SharedString::from(format!(
                                                    "live-mm-zoom-pct-{block_id}"
                                                )))
                                                .debug_selector(|| "live-mm-zoom-pct".into())
                                                .px(px(5.0))
                                                .py(px(2.0))
                                                .rounded(px(5.0))
                                                .cursor_pointer()
                                                .text_size(px(10.0))
                                                .line_height(px(14.0))
                                                .font_weight(gpui::FontWeight(600.))
                                                .text_color(ui.text_muted)
                                                // 点百分比 = 还原（回到适配宽度 /
                                                // 阅读尺寸）。
                                                .hover(|s| {
                                                    s.bg(ui.text.opacity(0.12)).text_color(ui.text)
                                                })
                                                .child(zoom_pct)
                                                .on_click(
                                                    move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                        ent.update(cx, |v, cx| {
                                                            v.mermaid_zoom_by(
                                                                block_id,
                                                                MermaidZoom::Reset,
                                                                cx,
                                                            )
                                                        });
                                                    },
                                                )
                                        })
                                        .child(step("+", MermaidZoom::In, "live-mm-zoom-in"))
                                })
                                .into_any_element(),
                        );
                    }
                    let mut top_right = div()
                        .absolute()
                        .top(px(6.0))
                        .right(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(4.0));
                    if !is_mermaid {
                        let wrap_ent = entity.clone();
                        let mut wrap_btn = div()
                            .id(("live-code-wrap", block_id))
                            .debug_selector(|| "live-code-wrap".into())
                            .cursor_pointer();
                        if !wrap {
                            wrap_btn = wrap_btn
                                .invisible()
                                .group_hover("live-code", |s| s.visible());
                        }
                        let wrap_btn = wrap_btn
                            .child(
                                card_pill(
                                    if wrap {
                                        ui.accent.opacity(0.16)
                                    } else {
                                        ui.text.opacity(0.05)
                                    },
                                    if wrap { ui.accent } else { ui.text_muted },
                                )
                                .child(if wrap {
                                    "换行 ✓"
                                } else {
                                    "换行"
                                }),
                            )
                            .hover(|s| s.opacity(0.85))
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                                    cx.stop_propagation();
                                    wrap_ent.update(cx, |v, cx| v.toggle_code_wrap(block_id, cx));
                                },
                            );
                        let lines_ent = entity.clone();
                        let mut lines_btn = div()
                            .id(("live-code-lines", block_id))
                            .debug_selector(|| "live-code-lines".into())
                            .cursor_pointer();
                        if !line_numbers {
                            lines_btn = lines_btn
                                .invisible()
                                .group_hover("live-code", |s| s.visible());
                        }
                        let lines_btn = lines_btn
                            .child(
                                card_pill(
                                    if line_numbers {
                                        ui.accent.opacity(0.16)
                                    } else {
                                        ui.text.opacity(0.05)
                                    },
                                    if line_numbers {
                                        ui.accent
                                    } else {
                                        ui.text_muted
                                    },
                                )
                                .child(if line_numbers {
                                    "行号 ✓"
                                } else {
                                    "行号"
                                }),
                            )
                            .hover(|s| s.opacity(0.85))
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                                    cx.stop_propagation();
                                    lines_ent.update(cx, |v, cx| {
                                        v.toggle_code_line_numbers(block_id, cx)
                                    });
                                },
                            );
                        top_right = top_right.child(wrap_btn).child(lines_btn);
                    }
                    card = card.child(top_right.child(copy_btn).into_any_element());
                    // Mermaid 源码 tab（编辑态）下方实时渲染预览（对齐 Winc raw_with_preview）。
                    if is_mermaid && showing_code {
                        match &mm_body {
                            Some(MermaidBody::Image { image, pending }) => {
                                let (nat_w, nat_h) = image.natural_size();
                                let (dw, dh) = match zoom {
                                    Some(z) => zoomed_size((nat_w, nat_h), z),
                                    None if wide => match self.mermaid_viewport_w(block_id) {
                                        Some(vp) => image.fit_width(vp),
                                        None => image.display_size(),
                                    },
                                    None => image.display_size(),
                                };
                                let fig_box = div()
                                    .w(px(dw))
                                    .h(px(dh))
                                    .flex_shrink_0()
                                    .child(image.render_element(dw, dh));
                                let fig = if *pending {
                                    fig_box
                                        .with_animation(
                                            ("live-mm-edit-pulse", block_id),
                                            Animation::new(Duration::from_millis(1600))
                                                .repeat()
                                                .with_easing(gpui::pulsating_between(0.45, 1.0)),
                                            |el, delta| el.opacity(delta),
                                        )
                                        .into_any_element()
                                } else {
                                    fig_box.into_any_element()
                                };
                                card = card.child(
                                    div()
                                        .id(("live-mermaid-live-preview", block_id))
                                        .debug_selector(|| "live-mermaid-live-preview".into())
                                        .w_full()
                                        .border_t_1()
                                        .border_color(colors.code_border)
                                        .px(px(12.0))
                                        .py(px(10.0))
                                        .overflow_x_scroll()
                                        .restrict_scroll_to_axis()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_shrink_0()
                                                .min_w(px(dw))
                                                .justify_center()
                                                .child(fig),
                                        ),
                                );
                            }
                            Some(MermaidBody::Source { error: Some(msg) }) => {
                                card = card.child(
                                    div()
                                        .id(("live-mermaid-live-error", block_id))
                                        .w_full()
                                        .border_t_1()
                                        .border_color(colors.code_border)
                                        .px(px(12.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.ui.error)
                                        .child(msg.clone()),
                                );
                            }
                            _ => {}
                        }
                    }
                    // 图模式回退源码时的 footer：失败给出原因 / 渲染中给出呼吸提示。
                    if is_mermaid && !showing_code && !show_image {
                        let (label, pending) = match &mm_body {
                            Some(MermaidBody::Source { error: Some(msg) }) => (msg.clone(), false),
                            _ => ("渲染中…".to_string(), true),
                        };
                        let foot = div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .text_size(px(11.0))
                            .text_color(ui.text_muted.opacity(0.7))
                            .child(label);
                        let foot_el = if pending {
                            foot.with_animation(
                                ("live-mm-foot", block_id),
                                Animation::new(Duration::from_millis(1600))
                                    .repeat()
                                    .with_easing(gpui::pulsating_between(0.5, 1.0)),
                                |el, delta| el.opacity(delta),
                            )
                            .into_any_element()
                        } else {
                            foot.into_any_element()
                        };
                        card = card.child(foot_el);
                    }
                    // 图体的横向滚动条：独立条带（排在滚动容器之后 —— 轨道挂
                    // 在视口坐标上，不跟着内容滚走）。只在画图时出现。
                    if let (Some(h_state), Some(h_handle)) = (mm_h_state, mm_h_handle) {
                        card = card.child(h_bar_strip(
                            ("live-mm-hbar", block_id),
                            h_state,
                            h_handle.clone(),
                            px(6.0),
                            ui.border.opacity(0.75),
                            ui.border_strong,
                            h_handle.max_offset().x > px(0.5),
                        ));
                    }
                    let group_last_line = close
                        .map(|c| rows[c].line)
                        .unwrap_or_else(|| rows[*code.last().unwrap()].line);
                    // 图模式不画光标（源码行未渲染，光标不可驻留——移动/
                    // 点击/搜索路径均已在 `mermaid_image_ranges` 处夹取）。
                    if !show_image
                        && rows[*open].line <= cursor.line
                        && cursor.line <= group_last_line
                    {
                        caret_el_ix = Some(row_els.len());
                    }
                    // Fallback target: the first code line (lands the cursor
                    // inside the block without flipping the card).
                    self.row_targets
                        .push((rows[*code.first().unwrap()].line, group_last_line));
                    if wide {
                        wide_rows.insert(row_els.len());
                    }
                    row_els.push(card.into_any_element());
                }
                Group::Html(idxs) => {
                    let first_line = rows[idxs[0]].line;
                    let last_block_line = rows[*idxs.last().unwrap()].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = idxs.iter().any(|pi| rows[*pi].plan.revealed);
                    if revealed {
                        // 源码态：上方代码卡片编辑源码 + 下方实时 HTML 预览（对齐 Winc / Group::Math）。
                        let mut group_el = div().w_full().flex_shrink_0().flex().flex_col();
                        let mut card = div()
                            .id(("live-html-source", first_line))
                            .debug_selector(|| "live-html-source".into())
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .rounded(px(8.0))
                            .overflow_hidden();
                        card.style().refine(&style.code_block);
                        let mut src = div()
                            .id(("live-html-src-inner", first_line))
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap();
                        for &pi in idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        card = card.child(src);
                        group_el = group_el.child(card);

                        let src_lines: Vec<&str> = idxs
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect();
                        let src_text = src_lines.join("\n");
                        let doc = html::parse(&src_text);
                        if !doc.blocks.is_empty() {
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            src_text.hash(&mut hasher);
                            let doc_hash = hasher.finish();
                            let mut next_id = 0usize;
                            let content = self.render_html_blocks(
                                &doc.blocks,
                                first_line,
                                last_block_line,
                                doc_hash,
                                &style,
                                &colors,
                                cx,
                                &mut next_id,
                            );
                            let preview_wrap = div()
                                .id(("live-html-preview", first_line))
                                .debug_selector(|| "live-html-preview".into())
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .mt_2()
                                .text_size(style.base_font_size_px)
                                .line_height(style.paragraph_line_height_value())
                                .text_color(colors.text)
                                .child(content)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                        if e.modifiers.platform {
                                            return;
                                        }
                                        window.focus(&this.focus, cx);
                                        this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            group_el = group_el.child(preview_wrap);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(group_el.into_any_element());
                    } else {
                        let src_lines: Vec<&str> = idxs
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect();
                        let src_text = src_lines.join("\n");
                        let doc = html::parse(&src_text);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        src_text.hash(&mut hasher);
                        let doc_hash = hasher.finish();
                        let mut next_id = 0usize;
                        let content = self.render_html_blocks(
                            &doc.blocks,
                            first_line,
                            last_block_line,
                            doc_hash,
                            &style,
                            &colors,
                            cx,
                            &mut next_id,
                        );
                        let mut block_el = div()
                            .id(("live-html", first_line))
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .my_3()
                            .text_size(style.base_font_size_px)
                            .line_height(style.paragraph_line_height_value())
                            .text_color(colors.text)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                    if e.modifiers.platform {
                                        return;
                                    }
                                    window.focus(&this.focus, cx);
                                    this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        if is_first {
                            block_el = block_el.mt_0();
                        }
                        if is_last {
                            block_el = block_el.mb_0();
                        }
                        if doc.blocks.is_empty() {
                            let placeholder = self.html_clickable_block(
                                SharedString::from(format!("live-html-empty-{first_line}")),
                                first_line,
                                div().w_full().h(px(8.)),
                                cx,
                            );
                            block_el = block_el.child(placeholder);
                        } else {
                            block_el = block_el.child(content);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(block_el.into_any_element());
                    }
                }
                Group::FrontMatter(idxs) => {
                    let first_line = rows[idxs[0]].line;
                    let last_block_line = rows[*idxs.last().unwrap()].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = idxs.iter().any(|pi| rows[*pi].plan.revealed);
                    if revealed {
                        // 源码态：原样逐行可编辑（与旧 FrontMatter 行一致）。
                        let mut src = div().w_full().flex_shrink_0().flex().flex_col();
                        for &pi in idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(src.into_any_element());
                    } else {
                        // 非编辑态：隐藏 `---` 分隔线，渲染为对齐键值卡片。
                        let mut entries: Vec<(usize, Option<String>, String)> = Vec::new();
                        for &pi in idxs {
                            let line_no = rows[pi].line;
                            let raw = self.buffer.line(line_no).unwrap_or("");
                            let trimmed = raw.trim();
                            if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
                                continue;
                            }
                            match front_matter_kv(raw) {
                                Some((k, v)) => {
                                    entries.push((line_no, Some(k.to_string()), v.to_string()))
                                }
                                None => entries.push((line_no, None, trimmed.to_string())),
                            }
                        }
                        let key_w = entries
                            .iter()
                            .filter_map(|(_, k, _)| k.as_deref())
                            .map(|k| {
                                k.chars()
                                    .map(|c| if c.is_ascii() { 7.4 } else { 13.5 })
                                    .sum::<f32>()
                                    + 10.0
                            })
                            .fold(44.0f32, f32::max);
                        let mut card = div()
                            .id(("live-fm", first_line))
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .my_3()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(ui.border.opacity(0.55))
                            .bg(editor_surface)
                            .px(px(14.))
                            .py(px(10.))
                            .text_size(px(13.5))
                            .line_height(rems(1.55))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                    if e.modifiers.platform {
                                        return;
                                    }
                                    window.focus(&this.focus, cx);
                                    this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        if is_first {
                            card = card.mt_0();
                        }
                        if is_last {
                            card = card.mb_0();
                        }
                        if entries.is_empty() {
                            card = card.child(div().h(px(4.)));
                        }
                        for (line_no, key, value) in entries {
                            let has_key = key.is_some();
                            let mut row = div()
                                .id(("live-fm-row", line_no))
                                .w_full()
                                .flex()
                                .items_start()
                                .rounded(px(4.))
                                .px(px(2.))
                                .py(px(1.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                        if e.modifiers.platform {
                                            return;
                                        }
                                        window.focus(&this.focus, cx);
                                        this.edit_no_scroll(cx, |m| m.move_to(line_no, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            let key_el = if let Some(k) = key {
                                div()
                                    .w(px(key_w))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(colors.accent)
                                            .child(k),
                                    )
                                    .child(div().text_color(colors.dim).child(":"))
                            } else {
                                div().w(px(key_w)).flex_shrink_0()
                            };
                            let value_color = if has_key { colors.text } else { colors.dim };
                            row = row.child(key_el).child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(value_color)
                                    .child(value),
                            );
                            card = card.child(row);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(card.into_any_element());
                    }
                }
                Group::Math {
                    open,
                    content,
                    close,
                } => {
                    let first_pi = open
                        .or_else(|| content.first().copied())
                        .or(*close)
                        .unwrap_or(0);
                    let last_pi = close
                        .or_else(|| content.last().copied())
                        .or(*open)
                        .unwrap_or(first_pi)
                        .max(first_pi);
                    let first_line = rows[first_pi].line;
                    let last_block_line = rows[last_pi].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = open
                        .iter()
                        .chain(content.iter())
                        .chain(close.iter())
                        .any(|pi| rows[*pi].plan.revealed);
                    let tex: String = if open.is_none() && close.is_none() && content.len() == 1 {
                        let pi = content[0];
                        let raw = self.buffer.line(rows[pi].line).unwrap_or("");
                        match &rows[pi].block {
                            Block::Math { start, end } => {
                                raw.get(*start..*end).unwrap_or("").to_string()
                            }
                            _ => rows[pi].plan.visible.to_string(),
                        }
                    } else {
                        content
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    let base_font = f32::from(style.base_font_size_px);
                    let error_color = theme.ui.error;
                    let vp_w = {
                        let w = f32::from(self.scroll.bounds().size.width);
                        if w > 1.0 {
                            w
                        } else {
                            f32::from(window.viewport_size().width)
                        }
                    };
                    let avail_w = if self.wide_doc {
                        (vp_w - 32.0).max(1.0)
                    } else {
                        (vp_w.min(780.0) - 64.0).max(1.0)
                    };
                    let click_line = open
                        .or_else(|| content.first().copied())
                        .unwrap_or(first_pi);
                    let click_line_no = rows[click_line].line;
                    let mut group_el = div().w_full().flex_shrink_0().flex().flex_col();
                    if revealed {
                        let mut card = div()
                            .id(("live-math-source", first_line))
                            .debug_selector(|| "live-math-source".into())
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .rounded(px(8.0))
                            .overflow_hidden();
                        card.style().refine(&style.code_block);
                        card.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                top: Some(gpui::Length::Definite(
                                    px(if is_first { 2.0 } else { 8.0 }).into(),
                                )),
                                bottom: Some(gpui::Length::Definite(px(0.0).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                        let mut src = div()
                            .id(("live-math-src-inner", first_line))
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap();
                        if let Some(pi) = *open
                            && rows[pi].line == cursor.line
                        {
                            caret_el_ix = Some(row_els.len());
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        for &pi in content {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        if let Some(pi) = *close
                            && rows[pi].line == cursor.line
                        {
                            caret_el_ix = Some(row_els.len());
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        card = card.child(src);
                        group_el = group_el.child(card);
                        let preview =
                            math_formula_el(&tex, base_font, avail_w, &colors, error_color, window);
                        let preview_wrap = div()
                            .id(("live-math-preview", first_line))
                            .debug_selector(|| "live-math-preview".into())
                            .w_full()
                            .flex()
                            .justify_center()
                            .items_center()
                            .py(px(base_font * 0.5))
                            .text_color(colors.text)
                            .child(preview)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.edit_no_scroll(cx, |m| m.move_to(click_line_no, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        group_el = group_el.child(preview_wrap);
                    } else {
                        let preview =
                            math_formula_el(&tex, base_font, avail_w, &colors, error_color, window);
                        let mut wrap = div()
                            .id(("live-math", first_line))
                            .debug_selector(|| "live-math".into())
                            .w_full()
                            .flex()
                            .justify_center()
                            .items_center()
                            .my(px(base_font * 0.5))
                            .text_color(colors.text);
                        if is_first {
                            wrap = wrap.mt(px(base_font * 0.25));
                        }
                        if is_last {
                            wrap = wrap.mb(px(base_font * 0.25));
                        }
                        wrap = wrap.child(preview).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e, window, cx| {
                                window.focus(&this.focus, cx);
                                this.edit_no_scroll(cx, |m| m.move_to(click_line_no, 0, false));
                                cx.notify();
                                cx.stop_propagation();
                            }),
                        );
                        group_el = group_el.child(wrap);
                    }
                    if open
                        .iter()
                        .chain(content.iter())
                        .chain(close.iter())
                        .any(|pi| rows[*pi].line == cursor.line)
                    {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((first_line, last_block_line));
                    row_els.push(group_el.into_any_element());
                }
                Group::Para(idxs) => {
                    // Consecutive paragraphs render as ONE block (preview
                    // parity: joined into a single paragraph there, so no
                    // inter-row margins). Image-only lines inside the run
                    // keep their shared card.
                    let first = &rows[idxs[0]];
                    let is_first = first.line == 0;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let mut d = div()
                        .w_full()
                        .flex_shrink_0()
                        .my_1()
                        .line_height(style.paragraph_line_height_value())
                        .debug_selector(|| "live-para".into());
                    if is_first {
                        d = d.mt_0();
                    }
                    if is_last {
                        d = d.mb_0();
                    }
                    let mut toc_outline: Option<Vec<(usize, u8, String)>> = None;
                    for pi in idxs {
                        let src = self.buffer.line(rows[*pi].line).unwrap_or("");
                        // `[TOC]` 单独成段：非 reveal 态渲染目录卡片；光标进入
                        // 该行（plan.revealed）自动切回原文 `[TOC]` 可编辑。
                        if !rows[*pi].plan.revealed && is_toc_line(src) {
                            let outline =
                                toc_outline.get_or_insert_with(|| outline_entries(rows.as_slice()));
                            d = d.child(self.toc_card(
                                outline,
                                &heading_numbers,
                                rows[*pi].line,
                                cx,
                            ));
                            continue;
                        }
                        // 纯图片行（一张或多张）渲染成图片；含文字的行走文本。
                        let use_rich = has_rich_inline_runs(&rows[*pi].plan)
                            && rows[*pi].line != cursor.line
                            && !find_marks.contains_key(&rows[*pi].line)
                            && !selection.is_some_and(|(s, e)| {
                                rows[*pi].line >= s.line && rows[*pi].line <= e.line
                            });
                        match (!rows[*pi].plan.revealed)
                            .then(|| parse_image_line_multi(src))
                            .flatten()
                        {
                            // 徽章式一行多图横排；单图也走这条路。
                            Some(images) => {
                                d = d.child(self.image_strip(&images, rows[*pi].line, cx))
                            }
                            None if use_rich => {
                                d = d.child(render_rich_inline_row(
                                    &rows[*pi],
                                    src,
                                    f32::from(style.base_font_size_px),
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ))
                            }
                            None => d = d.child(live_line(*pi, &mut paints, &entity, &colors)),
                        }
                    }
                    let a = rows[idxs[0]].line;
                    let b = rows[*idxs.last().unwrap()].line;
                    if a <= cursor.line && cursor.line <= b {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((a, b));
                    row_els.push(d.into_any_element());
                }
                Group::Quote(idxs) => {
                    let first = &rows[idxs[0]];
                    let depth = match first.block {
                        Block::Quote { depth, .. } => depth,
                        _ => 1,
                    };
                    let callout = first
                        .callout
                        .as_ref()
                        .filter(|c| c.is_first)
                        .map(|c| c.kind);
                    let is_first = first.line == 0;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let (border_color, bg, bw) = match callout {
                        Some(kind) => {
                            let accent = callout_accent(kind, &theme);
                            (
                                accent,
                                accent.opacity(if is_dark { 0.18 } else { 0.13 }),
                                px(4.),
                            )
                        }
                        None => (
                            colors.quote_bar,
                            ui.text.opacity(if is_dark { 0.05 } else { 0.03 }),
                            px(3.),
                        ),
                    };
                    let mut card = div()
                        .flex_shrink_0()
                        .my_3()
                        .py_3()
                        .pr_4()
                        .rounded(px(6.0))
                        .bg(bg);
                    card.style().refine(&gpui::StyleRefinement {
                        padding: gpui::EdgesRefinement {
                            left: Some(gpui::DefiniteLength::Absolute(
                                gpui::AbsoluteLength::Pixels(px(20.)),
                            )),
                            ..Default::default()
                        },
                        border_widths: gpui::EdgesRefinement {
                            left: Some(gpui::AbsoluteLength::Pixels(bw)),
                            ..Default::default()
                        },
                        border_color: Some(border_color),
                        ..Default::default()
                    });
                    if is_first {
                        card = card.mt_0();
                    }
                    if is_last {
                        card = card.mb_0();
                    }
                    if depth > 1 {
                        card = card.ml(px((depth - 1) as f32 * 20.0));
                    }
                    if let Some(kind) = callout {
                        let accent = callout_accent(kind, &theme);
                        card = card.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .mb_2()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight(700.))
                                .text_color(accent)
                                .child(div().size(px(10.)).rounded_full().bg(accent))
                                .child(kind.label().to_string())
                                .into_any_element(),
                        );
                    }
                    for pi in idxs {
                        let src = self.buffer.line(rows[*pi].line).unwrap_or("");
                        let use_rich = has_rich_inline_runs(&rows[*pi].plan)
                            && rows[*pi].line != cursor.line
                            && !find_marks.contains_key(&rows[*pi].line)
                            && !selection.is_some_and(|(s, e)| {
                                rows[*pi].line >= s.line && rows[*pi].line <= e.line
                            });
                        // 引用里的独占图片行同样渲染成卡片（预览同款）。
                        let el: gpui::AnyElement = match (!rows[*pi].plan.revealed)
                            .then(|| parse_image_line_multi(src))
                            .flatten()
                        {
                            Some(images) => self.image_strip(&images, rows[*pi].line, cx),
                            None if use_rich => render_rich_inline_row(
                                &rows[*pi],
                                src,
                                f32::from(style.base_font_size_px),
                                &colors,
                                theme.ui.error,
                                &footnote_numbers,
                                window,
                                cx,
                            ),
                            None => {
                                live_line(*pi, &mut paints, &entity, &colors).into_any_element()
                            }
                        };
                        card = card.child(el);
                    }
                    if idxs.iter().any(|pi| rows[*pi].line == cursor.line) {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets
                        .push((rows[idxs[0]].line, rows[*idxs.last().unwrap()].line));
                    row_els.push(card.into_any_element());
                }
                Group::Table(idxs) => {
                    let revealed = idxs.iter().any(|c| rows[*c].plan.revealed);
                    let src_lines: Vec<Line> = idxs
                        .iter()
                        .map(|c| {
                            Arc::new(self.buffer.line(rows[*c].line).unwrap_or("").to_string())
                        })
                        .collect();
                    let grid_rows: Vec<Vec<String>> =
                        src_lines.iter().map(|l| split_table_row(l)).collect();
                    // GFM: the delimiter row must carry the header's column
                    // count, otherwise this is not a table at all (same rule
                    // pulldown-cmark applies in the read-only preview).
                    let has_delimiter = grid_rows.len() > 1
                        && table_delimiter_cols(&src_lines[1])
                            .is_some_and(|c| c == grid_rows[0].len() && c > 0);
                    if revealed || !has_delimiter {
                        // Whole-block source view (`Cmd+/`) or not really a
                        // table: mono rows.
                        for pi in idxs {
                            if rows[*pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            self.row_targets.push((rows[*pi].line, rows[*pi].line));
                            row_els.push(
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(*pi, &mut paints, &entity, &colors))
                                    .into_any_element(),
                            );
                        }
                        window_counts.push(row_els.len() - els_before);
                        continue;
                    }

                    let start_line = rows[idxs[0]].line;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let col_count = grid_rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);
                    let aligns: Vec<CellAlign> = (0..col_count)
                        .map(|c| {
                            grid_rows
                                .get(1)
                                .and_then(|r| r.get(c))
                                .map(|c| align_of(c))
                                .unwrap_or(CellAlign::None)
                        })
                        .collect();
                    // The active cell is absent on the (hidden) delimiter row;
                    // Winc does not draw a toolbar in that state either.
                    let active = self
                        .table_active_cell(rows.as_slice(), idxs, cursor)
                        .filter(|(line, ..)| {
                            !crate::editor::markdown_live::table_ops::is_delimiter_row(
                                self.buffer.line(*line).unwrap_or(""),
                            )
                        });

                    // ── Winc-style table layout ─────────────────────────────
                    // Text is one step smaller than body copy; every cell is
                    // measured with its actual styled runs (header bold, live
                    // cell markers revealed) to derive per-column min/max
                    // widths, then widths are water-filled across the table
                    // column plus the side margins (bleed), falling back to a
                    // horizontal scroller only when even that cannot hold the
                    // minimum widths.
                    let base_font_px = style.base_text_style.font_size.to_pixels(window.rem_size());
                    let base_font = f32::from(base_font_px);
                    let metrics = TableMetrics::from_base(base_font);
                    let table_font_px = px(metrics.font);
                    let table_line_h = window.pixel_snap(px(metrics.line_h));
                    let (raw_table_caret_h, raw_table_caret_y) =
                        visual_caret_metrics(table_font_px, table_line_h);
                    let table_caret_h = window.pixel_snap(raw_table_caret_h);
                    let table_caret_y_offset = window.pixel_snap(raw_table_caret_y);
                    let table_refs = self.planned_refs.clone();
                    let mut min_widths = vec![metrics.padding_x(); col_count];
                    let mut max_widths = vec![metrics.padding_x(); col_count];
                    let mut table_rows_data: Vec<(usize, usize, Vec<TableCellBuild>)> = Vec::new();
                    for (di, src_line) in src_lines.iter().enumerate() {
                        // Row 1 is the GFM delimiter row: structural, never drawn.
                        if di == 1 {
                            continue;
                        }
                        let row_line = rows[idxs[di]].line;
                        let is_header = di == 0;
                        let spans = table_cell_spans(src_line);
                        let mut cells = Vec::with_capacity(col_count);
                        for col in 0..col_count {
                            let (s, e) = spans
                                .get(col)
                                .copied()
                                .unwrap_or((src_line.len(), src_line.len()));
                            let raw = &src_line[s..e];
                            let lead = raw.len() - raw.trim_start().len();
                            let trail = raw.len() - raw.trim_end().len();
                            let content = (s + lead)..(e - trail).max(s + lead);
                            let active_here = active
                                .as_ref()
                                .is_some_and(|(l, c, _)| *l == row_line && *c == col);
                            let plan = if active_here {
                                let byte = byte_for_col(src_line, cursor.col);
                                plan_cell_edit(src_line, content.clone(), Some(byte), &table_refs)
                            } else {
                                plan_cell(src_line, content.clone(), None, &table_refs)
                            };
                            let mut base = row_base_style(&plan, &style);
                            if is_header {
                                base.refine(&gpui::TextStyleRefinement {
                                    font_weight: Some(gpui::FontWeight::BOLD),
                                    ..Default::default()
                                });
                            }
                            let mut runs =
                                runs_for_row(&plan, &base, &colors, &style, &self.hl, &theme);
                            if let Some((sel_s, sel_e)) = selection {
                                let line_len = src_line.chars().count();
                                if let Some((cs, ce, _)) =
                                    line_selection(sel_s, sel_e, row_line, line_len)
                                {
                                    let bs = byte_for_col(src_line, cs).max(content.start);
                                    let be = byte_for_col(src_line, ce).min(content.end);
                                    if be > bs {
                                        let vsel = (
                                            vis_for_src(&plan.segs, bs),
                                            vis_for_src(&plan.segs, be),
                                        );
                                        runs = apply_selection(
                                            runs,
                                            plan.visible.len(),
                                            Some(vsel),
                                            colors.selection,
                                        );
                                    }
                                }
                            }
                            if !plan.visible.is_empty() {
                                let (line_w, atom_w) =
                                    measure_table_cell(&plan.visible, &runs, table_font_px, window);
                                // 向上取整并留 1px 余量：GPUI 布局按像素取整/裁切，
                                // 恰好等于自然宽的列会把最后一个字/单词挤到下一行。
                                let line_w = line_w.ceil() + CELL_SLACK;
                                let atom_w = atom_w.ceil() + CELL_SLACK;
                                min_widths[col] =
                                    min_widths[col].max(column_min_width(metrics, line_w, atom_w));
                                max_widths[col] = max_widths[col].max(line_w + metrics.padding_x());
                            }
                            let caret_vis = (active_here && show_caret).then(|| {
                                let byte = byte_for_col(src_line, cursor.col);
                                vis_for_src(&plan.segs, byte).min(plan.visible.len())
                            });
                            let (caret_block_width, caret_block_text) = if active_here && show_caret
                            {
                                let ch = src_line.chars().nth(cursor.col);
                                Self::caret_block_for(
                                    cursor_shape,
                                    ch,
                                    &base,
                                    table_font_px,
                                    table_caret_h,
                                    window,
                                    cx,
                                )
                            } else {
                                (CURSOR_WIDTH, None)
                            };
                            cells.push(TableCellBuild {
                                col,
                                plan,
                                runs,
                                content,
                                align: aligns.get(col).copied().unwrap_or(CellAlign::None),
                                active: active_here,
                                caret_vis,
                                caret_block_width,
                                caret_block_text,
                            });
                        }
                        table_rows_data.push((di, row_line, cells));
                    }

                    // Available width inside this row's wrapper: default rows
                    // use the 780px reading column (px_8 padding), full-width
                    // document mode uses px_4 padding.
                    let vp_w = {
                        let w = f32::from(self.scroll.bounds().size.width);
                        if w > 1.0 {
                            w
                        } else {
                            f32::from(window.viewport_size().width)
                        }
                    };
                    let wide_doc = self.wide_doc;
                    let avail_w = if wide_doc {
                        (vp_w - 32.0).max(1.0)
                    } else {
                        (vp_w - 64.0).max(1.0)
                    };
                    let col_w = if wide_doc {
                        avail_w
                    } else {
                        (vp_w.min(780.0) - 64.0).max(1.0)
                    };
                    let bleed_left = if wide_doc {
                        0.0
                    } else {
                        ((vp_w - 780.0) / 2.0).max(0.0)
                    };
                    let bleed_right = if wide_doc {
                        0.0
                    } else {
                        (avail_w - bleed_left - col_w).max(0.0)
                    };
                    let budget = (col_w + bleed_left + bleed_right - 1.0).max(1.0);
                    let widths = column_widths(&min_widths, &max_widths, budget);
                    // Winc's table rect adds 1 to the sum of column widths
                    // for the outer frame; our outer box is border-box with
                    // 1px borders on both sides, so reserve one more pixel
                    // from the final column so the inside fits exactly.
                    let total: f32 = widths.iter().sum::<f32>() + 1.0;
                    let (content_left, bleed) = if wide_doc {
                        (0.0, (0.0, 0.0))
                    } else {
                        (bleed_left, (bleed_left, bleed_right))
                    };
                    let (rel_x, scroll_view) = table_place(0.0, col_w, total, bleed);
                    let table_left = (content_left + rel_x).max(0.0);
                    let overflow = scroll_view.is_some();
                    let (h_state, h_handle) = self.h_scroll.slot(start_line, cx);

                    let mut render_widths = widths.clone();
                    if let Some(last) = render_widths.last_mut() {
                        *last = (*last - 1.0).max(1.0);
                    }

                    // Build the grid: header fill + rounded frame, row
                    // separators only (no vertical lines, no zebra), bold
                    // header text, Winc text/padding/line-height.
                    let mut grid = div()
                        .id(("live-table", start_line))
                        .debug_selector(|| "live-table-outer".into())
                        .w(px(total))
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .rounded(px(TABLE_RADIUS))
                        .border_1()
                        .border_color(colors.table_frame)
                        .overflow_hidden()
                        .text_size(table_font_px)
                        .line_height(px(metrics.line_h))
                        .text_color(colors.text);
                    for (di, row_line, cells) in table_rows_data {
                        let is_header = di == 0;
                        let mut row_div = div()
                            .w_full()
                            .flex()
                            .flex_shrink_0()
                            .min_h(px(metrics.min_row_height()));
                        if is_header {
                            row_div = row_div
                                .bg(colors.table_head)
                                .rounded_tl(px(TABLE_RADIUS))
                                .rounded_tr(px(TABLE_RADIUS));
                        } else {
                            row_div = row_div.border_t(px(1.0)).border_color(colors.table_line);
                        }
                        for cell in cells {
                            let col = cell.col;
                            let align = match cell.align {
                                CellAlign::Center => TextAlign::Center,
                                CellAlign::Right => TextAlign::Right,
                                _ => TextAlign::Left,
                            };
                            let mut cell_div = div()
                                .w(px(render_widths[col]))
                                .flex_shrink_0()
                                .px(px(metrics.pad_x))
                                .py(px(metrics.pad_y))
                                .text_align(align);
                            if cell.active {
                                cell_div = cell_div.debug_selector(move || {
                                    format!("live-table-active-{di}-{col}")
                                });
                            } else {
                                cell_div = cell_div
                                    .debug_selector(move || format!("live-table-cell-{di}-{col}"));
                            }
                            let cell_caret_h = if cell.active { table_caret_h } else { px(0.0) };
                            let cell_caret_y = if cell.active {
                                table_caret_y_offset
                            } else {
                                px(0.0)
                            };
                            let live = LiveLine::new(
                                SharedString::from(format!("live-table-cell-{row_line}-{col}")),
                                cell.plan.visible.clone(),
                                cell.runs,
                                row_line,
                                entity.clone(),
                                false,
                                cell.caret_vis,
                                colors.caret,
                                CURSOR_WIDTH,
                                cell_caret_h,
                            )
                            .with_cell_segs(cell.plan.segs.clone(), cell.content.clone())
                            .with_caret_shape(cursor_shape)
                            .with_caret_opacity(caret_opacity)
                            .with_caret_metric_height(caret_metric_height)
                            .with_caret_y_offset(cell_caret_y)
                            .with_cell_key(row_line, col);
                            let live = if cell.active {
                                live.with_caret_block(cell.caret_block_width, cell.caret_block_text)
                            } else {
                                live
                            };
                            let hit_key = (row_line, col);
                            let cell_el = cell_div
                                .child(live)
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(
                                        move |this, event: &gpui::MouseDownEvent, window, cx| {
                                            let Some(c) = this.cell_col_at(
                                                hit_key.0,
                                                hit_key.1,
                                                event.position,
                                            ) else {
                                                return;
                                            };
                                            this.on_table_cell_mouse_down(
                                                hit_key.0,
                                                c,
                                                event.click_count,
                                                event.modifiers.shift,
                                                window,
                                                cx,
                                            );
                                        },
                                    ),
                                )
                                .on_mouse_move(cx.listener(
                                    move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                                        if !matches!(
                                            event.pressed_button,
                                            Some(gpui::MouseButton::Left)
                                        ) {
                                            return;
                                        }
                                        let Some(c) =
                                            this.cell_col_at(hit_key.0, hit_key.1, event.position)
                                        else {
                                            return;
                                        };
                                        this.on_table_cell_drag(hit_key.0, c, cx);
                                    },
                                ));
                            row_div = row_div.child(cell_el.into_any_element());
                        }
                        grid = grid.child(row_div);
                    }

                    // Stage: gripless table body in its scroll viewport (if
                    // overflowing), Winc edge fades, reserved scrollbar room,
                    // and the floating toolbar above the table.
                    let bg = editor_bg;
                    let mut table_area = div().relative().w_full().flex_shrink_0();
                    if overflow {
                        let scroll = div()
                            .id(("live-table-scroll", start_line))
                            .debug_selector(|| "live-table-scroll".into())
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&h_handle)
                            .child(grid);
                        table_area = table_area.child(scroll);
                        let max_scroll = (total - avail_w).max(0.0);
                        let off = (-f32::from(h_handle.offset().x)).clamp(0.0, max_scroll);
                        let left_strength = (off / TABLE_FADE).min(1.0);
                        let right_strength = ((max_scroll - off) / TABLE_FADE).min(1.0);
                        if left_strength > 0.001 {
                            table_area =
                                table_area.child(table_fade_overlay(true, left_strength, bg));
                        }
                        if right_strength > 0.001 {
                            table_area =
                                table_area.child(table_fade_overlay(false, right_strength, bg));
                        }
                    } else {
                        let row = div().w_full().flex().flex_shrink_0().justify_start();
                        let row = if table_left > 0.01 {
                            row.child(div().ml(px(table_left)).flex().flex_shrink_0().child(grid))
                        } else {
                            row.child(grid)
                        };
                        table_area = table_area.child(row);
                    }
                    let mut stage = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .relative()
                        .mt_0()
                        .flex_shrink_0();
                    if !is_last {
                        stage = stage.mb(px(base_font));
                    }
                    stage = stage.child(table_area);
                    if overflow {
                        stage = stage.child(h_bar_strip(
                            ("live-table-hbar", start_line),
                            h_state,
                            h_handle.clone(),
                            px(SCROLL_BAR_ROOM),
                            ui.border.opacity(0.7),
                            ui.border_strong,
                            true,
                        ));
                    }
                    if let Some((_, active_col, _)) = active.as_ref() {
                        let cur_align = aligns.get(*active_col).copied().unwrap_or(CellAlign::None);
                        let toolbar_left = if overflow { 0.0 } else { table_left };
                        stage = stage.child(table_toolbar(
                            entity.clone(),
                            start_line,
                            cur_align,
                            table_toolbar_inside,
                            px(toolbar_left),
                            &colors,
                            ui,
                        ));
                    }
                    if idxs.iter().any(|pi| rows[*pi].line == cursor.line) {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets
                        .push((rows[idxs[0]].line, rows[*idxs.last().unwrap()].line));
                    let menu_ent = entity.clone();
                    let row_el = stage
                        .context_menu(
                            ("live-table-menu", start_line),
                            move |menu, _window, _cx| table_menu_body(menu, menu_ent.clone()),
                        )
                        .into_any_element();
                    table_rows.insert(row_els.len());
                    row_els.push(row_el);
                }
            }
            window_counts.push(row_els.len() - els_before);
        }
        self.last_window_counts = if virtualized {
            window_counts
        } else {
            Vec::new()
        };

        if virtualized && v_bot_px > 0.0 {
            row_els.push(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(v_bot_px))
                    .into_any_element(),
            );
        }
        #[cfg(test)]
        {
            self.last_render_stats = (geometry.group_count(), v_hi - v_lo + 1, virtualized);
        }

        if rows.is_empty() || self.buffer.is_empty() {
            let show_ph = self.buffer.is_empty() && !focused && !self.placeholder.is_empty();
            if show_ph {
                self.row_targets.push((0, 0));
                row_els.push(
                    div()
                        .text_color(colors.marker)
                        .child(self.placeholder.clone())
                        .into_any_element(),
                );
            } else if rows.is_empty() {
                let ent = entity.clone();
                let (empty_block_width, empty_block_text) = Self::caret_block_for(
                    cursor_shape,
                    None,
                    &style.base_text_style,
                    base_font_size,
                    caret_metric_height,
                    window,
                    cx,
                );

                self.row_targets.push((0, 0));
                row_els.push(
                    div()
                        .flex_1()
                        .child(
                            LiveLine::new(
                                ("live-line", 0usize),
                                SharedString::from(""),
                                vec![],
                                0,
                                ent,
                                false,
                                show_caret.then_some(0),
                                colors.caret,
                                CURSOR_WIDTH,
                                caret_metric_height,
                            )
                            .with_caret_shape(cursor_shape)
                            .with_caret_opacity(caret_opacity)
                            .with_caret_metric_height(caret_metric_height)
                            .with_caret_y_offset(base_caret_y_offset)
                            .with_caret_block(empty_block_width, empty_block_text),
                        )
                        .into_any_element(),
                );
            }
        }

        // Scroll-to-caret: bring the caret's *own row* into view, minimally.
        //
        // The rows column registers one child per group with the scroll
        // handle, and a group can be far taller than the viewport (a table
        // grid, a code card, a quote/paragraph run). GPUI's element-level
        // `scroll_to_item` resolves that case by pinning the child's **top**
        // edge to the viewport top (`scroll_handle_aligns_tall_children_to_top_edge`),
        // which yanks the view up to the block's first row whenever the caret
        // sits on a later row — pushing the row being edited off-screen and
        // making it permanently unreachable. That is the bug this fixes.
        //
        // Two steps, because a scroll can only be computed from bounds that
        // already exist:
        //
        // 1. *here* (before layout): if the caret row's element is known, ask
        //    the scroll handle to bring that element into view — but only when
        //    the caret row is not already inside the viewport, so typing in a
        //    tall table never scrolls at all;
        // 2. *next frame* (`correct_caret_scroll`): re-measure the caret row's
        //    own rect (now exact, post-layout) and, if the block-level scroll
        //    of step 1 left it outside the viewport, nudge by the minimal
        //    amount. This is what makes a tall container behave like a normal
        //    line: the container's top edge is never the final resting place.
        if self.scroll_to_cursor {
            match caret_el_ix {
                Some(ix) => {
                    // Skip the element-level scroll when the caret row is
                    // already visible (the common typing case: no movement at
                    // all). Unknown geometry (row not painted yet) must still
                    // scroll, otherwise a long jump never reaches its target.
                    if self.caret_row_in_view() != Some(true) {
                        self.scroll.scroll_to_item(ix);
                    }
                    self.caret_scroll_passes = CARET_SCROLL_CORRECTION_PASSES;
                    self.schedule_caret_scroll_correction(cx);
                }
                None => self.scroll_to_cursor = false,
            }
        }

        // Outline (Typora Outline parity) + current section highlight.
        // Hidden panel: skip the O(rows) scan entirely (large docs pay it
        // per frame otherwise).
        let (outline, current_section) = if self.show_outline {
            let outline = outline_entries(rows.as_slice());
            let current = outline
                .iter()
                .rfind(|(line, _, _)| *line <= cursor.line)
                .map(|(line, _, _)| *line);
            (outline, current)
        } else {
            (Vec::new(), None)
        };

        let (stat_chars, stat_lines, sel_chars) = self.status_bar_counts();
        let vim_label = self
            .vim
            .as_ref()
            .map(|vim| vim.mode.indicator())
            .unwrap_or("Vim");
        let vim_on = self.vim.is_some();
        let show_outline = self.show_outline;
        let show_source = self.show_source;
        let focus_mode = self.focus_mode;
        let typewriter_mode = self.typewriter_mode;
        let heading_numbers_on = self.heading_numbers;
        let status = div()
            .id("live-status-bar")
            .debug_selector(|| "live-status".into())
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .mt(px(2.))
            .pt(px(6.))
            .border_t_1()
            .border_color(ui.border.opacity(0.4))
            .text_size(px(11.))
            .text_color(ui.text_muted)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("live-vim-chip")
                            .debug_selector(|| "live-vim-chip".into())
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .when(vim_on, |this| {
                                this.bg(ui.accent.opacity(0.15)).text_color(ui.accent)
                            })
                            .when(!vim_on, |this| this.bg(editor_surface.opacity(0.4)))
                            .hover(|this| this.bg(editor_hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_vim(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child(vim_label),
                    )
                    .child(format!("行 {}, 列 {}", cursor.line + 1, cursor.col + 1))
                    .child(
                        div()
                            .id("live-stats-chip")
                            .debug_selector(|| "live-stats-chip".into())
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .when(self.stats_popover_open, |this| {
                                this.bg(ui.accent.opacity(0.15)).text_color(ui.accent)
                            })
                            .hover(|this| this.bg(editor_hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.stats_popover_open = !this.stats_popover_open;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            )
                            .child(format!("共 {stat_chars} 字 · {stat_lines} 行")),
                    )
                    .when_some(sel_chars, |this, n| {
                        this.child(
                            div()
                                .text_color(ui.text_muted.opacity(0.8))
                                .child(format!("已选 {n} 字")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    // 全宽：单个按钮切换整个文档的渲染宽度（未选中 = 标宽
                    // 780px 阅读窄栏，选中 = 所有行铺满编辑器宽度）。选中态
                    // 高亮，与「源码」「大纲」同款样式。
                    .child(
                        div()
                            .id("live-width-toggle")
                            .debug_selector(|| "live-width-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if wide_doc { ui.accent } else { ui.text_muted })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("全宽")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_wide_doc(cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-source-toggle")
                            .debug_selector(|| "live-source-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if show_source {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("源码")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_show_source(cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-outline-toggle")
                            .debug_selector(|| "live-outline-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if show_outline {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("大纲")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.show_outline = !this.show_outline;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-focus-toggle")
                            .debug_selector(|| "live-focus-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if focus_mode { ui.accent } else { ui.text_muted })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("专注")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.focus_mode = !this.focus_mode;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-typewriter-toggle")
                            .debug_selector(|| "live-typewriter-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if typewriter_mode {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("打字机")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.typewriter_mode = !this.typewriter_mode;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-numbers-toggle")
                            .debug_selector(|| "live-numbers-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if heading_numbers_on {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("编号")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.heading_numbers = !this.heading_numbers;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    ),
            );

        // Toggleable outline side panel: click jumps (focus kept).
        let outline_panel = show_outline.then(|| {
            div()
                .id("live-outline")
                .w(px(230.))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(ui.border.opacity(0.5))
                .bg(editor_surface)
                .flex()
                .flex_col()
                .py_4()
                .child(
                    div()
                        .px(px(12.))
                        .mb_2()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight(600.))
                        .text_color(ui.text_muted)
                        .child("大纲"),
                )
                .child(if outline.is_empty() {
                    div()
                        .px(px(12.))
                        .text_size(px(12.))
                        .text_color(ui.text_muted.opacity(0.6))
                        .child("暂无标题")
                        .into_any_element()
                } else {
                    div()
                        .id("live-outline-list")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px(px(6.))
                        .children(outline.iter().map(|(line, level, title)| {
                            let line = *line;
                            let current = Some(line) == current_section;
                            div()
                                .id(("live-outline-item", line))
                                .pl(px(6. + (*level as f32 - 1.) * 12.))
                                .pr(px(6.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .whitespace_nowrap()
                                .truncate()
                                .overflow_hidden()
                                .cursor_pointer()
                                .text_color(if current { ui.accent } else { ui.text })
                                .when(current, |this| this.bg(ui.accent.opacity(0.12)))
                                .hover(|this| this.bg(ui.tab_hover_background))
                                .child(title.clone())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _e, window, cx| {
                                        window.focus(&this.focus, cx);
                                        this.edit(cx, |m| m.move_to(line, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                )
                                .into_any_element()
                        }))
                        .into_any_element()
                })
        });

        // Find bar (Typora Cmd+F parity): query + count + prev/next/close,
        // option chips, collapsible replace row. Fixed above the content.
        // Slash `/` 语法块补全浮层（Notion/Typora 风格）：跟随光标所在行的 `/` 坐标
        // 悬浮在下方（贴近底部时自动翻转到上方），可上下键滚动切换，不挤占文档流。
        let slash_overlay: Option<gpui::AnyElement> = active_slash.zip(slash_menu_pos).map(
            |((_query, items), (position, anchor))| {
                let sel = self.slash_index.min(items.len() - 1);
                let mut bar = div()
                    .id("live-slash-bar")
                    .debug_selector(|| "live-slash-bar".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(260.))
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .track_scroll(&self.slash_scroll)
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .p(px(4.))
                    .rounded(px(8.))
                    .bg(editor_float)
                    .border_1()
                    .border_color(ui.border.opacity(0.65))
                    .shadow_md();
                for (i, cmd_ix) in items.iter().copied().enumerate() {
                    let cmd = &SLASH_COMMANDS[cmd_ix];
                    let (title, hint) = (cmd.title, cmd.hint);
                    let active = i == sel;
                    let item = div()
                        .id(("live-slash", cmd_ix))
                        .debug_selector(|| "live-slash-item".into())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .flex_shrink_0()
                        .w_full()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .when(active, |this| this.bg(ui.accent.opacity(0.12)))
                        .hover(|this| this.bg(ui.tab_hover_background))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(if active { ui.accent } else { ui.text })
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(ui.text_muted.opacity(0.7))
                                .child(hint),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e, window, cx| {
                                window.focus(&this.focus, cx);
                                this.slash_index = i;
                                this.apply_slash(cmd_ix, cx);
                                cx.stop_propagation();
                            }),
                        );
                    bar = bar.child(item);
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(anchor)
                        .snap_to_window_with_margin(px(8.0))
                        .child(bar),
                )
                .with_priority(100)
                .into_any_element()
            },
        );

        // 链接/图片/锚点路径补全浮层：与 Slash 菜单同款跟随光标定位浮层。
        let suggest_overlay: Option<gpui::AnyElement> = active_suggest.zip(suggest_menu_pos).map(
            |((ctx, items), (position, anchor))| {
                let sel = self.suggest_index.min(items.len() - 1);
                let mut bar = div()
                    .id("live-suggest-bar")
                    .debug_selector(|| "live-suggest-bar".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(300.))
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .track_scroll(&self.suggest_scroll)
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .p(px(4.))
                    .rounded(px(8.))
                    .bg(editor_float)
                    .border_1()
                    .border_color(ui.border.opacity(0.65))
                    .shadow_md();
                for (i, item) in items.iter().cloned().enumerate() {
                    let active = i == sel;
                    let ctx_for_click = ctx.clone();
                    bar = bar.child(
                        div()
                            .id(("live-suggest", i))
                            .debug_selector(move || format!("live-suggest-{i}"))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .flex_shrink_0()
                            .w_full()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(active, |this| this.bg(ui.accent.opacity(0.12)))
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(if active { ui.accent } else { ui.text })
                                    .child(item.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted.opacity(0.7))
                                    .child(item.detail.clone()),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.suggest_index = i;
                                    this.apply_suggestion(&ctx_for_click, &item, cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(anchor)
                        .snap_to_window_with_margin(px(8.0))
                        .child(bar),
                )
                .with_priority(100)
                .into_any_element()
            },
        );

        // 选区格式工具栏浮层（Bold/Italic/Strike/Code/Highlight/Link），
        // 只在视图聚焦且有**单行选区**时出现；按钮不抢焦点、不打开新撤销步。
        let selection_toolbar = selection_toolbar_pos.map(|(position, anchor)| {
            let mk_fmt = |label: &'static str, sel: &'static str, mark: &'static str| {
                let ent = entity.clone();
                let mark = mark.to_string();
                div()
                    .id(format!("live-sel-fmt-{sel}"))
                    .debug_selector(move || format!("live-sel-fmt-{sel}"))
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .line_height(px(16.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(ui.text)
                    .hover(|s| s.bg(ui.tab_hover_background).text_color(ui.accent))
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                            cx.stop_propagation();
                            let mark = mark.clone();
                            ent.update(cx, |v, cx| v.apply_format_mark(&mark, cx));
                        },
                    )
            };
            let link_ent = entity.clone();
            let link_btn = div()
                .id("live-sel-fmt-link")
                .debug_selector(|| "live-sel-fmt-link".into())
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .line_height(px(16.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(ui.text)
                .hover(|s| s.bg(ui.tab_hover_background).text_color(ui.accent))
                .child("链接")
                .on_mouse_down(
                    MouseButton::Left,
                    move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                        cx.stop_propagation();
                        link_ent.update(cx, |v, cx| v.apply_format_link(cx));
                    },
                );
            let bar = div()
                .id("live-selection-toolbar")
                .debug_selector(|| "live-selection-toolbar".into())
                .flex()
                .items_center()
                .gap(px(1.0))
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(ui.border.opacity(0.65))
                .bg(editor_float)
                .child(mk_fmt("B", "bold", "**"))
                .child(mk_fmt("I", "italic", "*"))
                .child(mk_fmt("S", "strike", "~~"))
                .child(mk_fmt("</>", "code", "`"))
                .child(mk_fmt("H", "highlight", "=="))
                .child(link_btn);
            gpui::deferred(
                gpui::anchored()
                    .position(position)
                    .anchor(anchor)
                    .snap_to_window_with_margin(px(8.0))
                    .child(bar),
            )
            .with_priority(100)
            .into_any_element()
        });

        // 图片拖拽缩放时的尺寸预览胶囊（跟随鼠标）。
        let image_resize_preview = self.image_resize.as_ref().filter(|r| r.dragging).map(|r| {
            let w = r.width.round().max(1.0) as u32;
            let h = (r.width / r.ratio).round().max(1.0) as u32;
            let pill = div()
                .id("live-image-resize-preview")
                .debug_selector(|| "live-image-resize-preview".into())
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(ui.accent)
                .text_size(px(11.0))
                .line_height(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::white())
                .child(format!("{w} × {h}"));
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(
                        px(f32::from(r.pointer.x)),
                        px(f32::from(r.pointer.y) - 12.0),
                    ))
                    .anchor(gpui::Anchor::BottomCenter)
                    .snap_to_window_with_margin(px(8.0))
                    .child(pill),
            )
            .with_priority(100)
            .into_any_element()
        });

        // 代码块语言徽章下拉菜单浮层（PopupMenu）。
        let code_lang_overlay = self
            .code_lang_menu
            .clone()
            .zip(self.code_lang_menu_position)
            .map(|(menu, position)| {
                let menu_focus = menu.focus_handle(cx);
                if !menu_focus.contains_focused(window, cx) {
                    menu_focus.focus(window, cx);
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(gpui::Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.0))
                        .child(menu),
                )
                .with_priority(100)
                .into_any_element()
            });

        // 菜单刚关闭（Esc / 点菜单项 / 点别处）：焦点还悬在已卸载的菜单句柄
        // 上，这里把它还回编辑器，键盘输入才不会失联。
        if self.code_lang_menu_restore_focus && self.code_lang_menu.is_none() {
            self.code_lang_menu_restore_focus = false;
            window.focus(&self.focus, cx);
        }

        // 横向滚动条收帧：淘汰文档里已不存在的块（`wide_anchors` 就是全部
        // 可能带横向条的块）。滚出窗口/切源码视图的块保留句柄与滚动位置。
        self.h_scroll.end_frame(&geometry.wide_anchors);
        // 「全宽」状态按块首行记账，行号会随编辑漂移 —— 收帧时裁到仍存在的块。
        self.prune_wide_blocks();
        self.prune_folded_headings();

        let focus_active_el_ix = if self.focus_mode { caret_el_ix } else { None };

        // 文末脚注汇总卡片（MVP：定义行仍保留原位置，额外在底部汇总一份可
        // 点击回跳的清单；show_source 源码模式不显示）。
        if !self.show_source && !rows.is_empty() {
            let mut defs: Vec<(usize, usize, String, Option<usize>)> = Vec::new();
            for row in rows.iter() {
                let Block::FootnoteDef {
                    label_start,
                    label_end,
                    content,
                } = &row.block
                else {
                    continue;
                };
                let Some(src) = self.buffer.line(row.line) else {
                    continue;
                };
                let label = src.get(*label_start..*label_end).unwrap_or("");
                let norm = inline::norm_label(label);
                let number = footnote_numbers
                    .get(&norm)
                    .copied()
                    .unwrap_or(defs.len() + 1);
                let needle = format!("[^{label}]");
                let ref_line = rows.iter().find_map(|r| {
                    if matches!(r.block, Block::FootnoteDef { .. }) {
                        return None;
                    }
                    let line_str = self.buffer.line(r.line)?;
                    line_str.contains(&needle).then_some(r.line)
                });
                let text = src.get(*content..).unwrap_or("").trim().to_string();
                defs.push((row.line, number, text, ref_line));
            }
            if !defs.is_empty() {
                let mut card = div()
                    .id("live-footnote-summary")
                    .debug_selector(|| "live-footnote-summary".into())
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .my_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(ui.border.opacity(0.5))
                    .bg(editor_surface)
                    .px(px(14.))
                    .py(px(10.))
                    .text_size(px(13.5))
                    .line_height(rems(1.55))
                    .child(
                        div()
                            .pb(px(4.))
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(ui.text_muted)
                            .child("脚注"),
                    );
                for (def_line, num, text, ref_line) in defs {
                    card = card.child(
                        div()
                            .id(("live-footnote-summary-item", def_line))
                            .debug_selector(|| "live-footnote-summary-item".into())
                            .w_full()
                            .flex()
                            .items_start()
                            .gap_1()
                            .rounded(px(4.))
                            .px(px(2.))
                            .py(px(1.))
                            .cursor_pointer()
                            .hover(|s| s.bg(ui.tab_hover_background))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.jump_to_line(def_line, cx);
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.))
                                    .rounded(px(4.))
                                    .bg(colors.accent.opacity(0.12))
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors.accent)
                                    .child(format!("[{num}]")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(ui.text.opacity(0.9))
                                    .child(text),
                            )
                            .when_some(ref_line, |this, target_line| {
                                this.child(
                                    div()
                                        .id(("live-footnote-backref", def_line))
                                        .debug_selector(|| "live-footnote-backref".into())
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .rounded(px(4.))
                                        .text_size(px(12.))
                                        .text_color(ui.text_muted)
                                        .hover(|s| {
                                            s.bg(colors.accent.opacity(0.14))
                                                .text_color(colors.accent)
                                        })
                                        .child("↩")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, window, cx| {
                                                window.focus(&this.focus, cx);
                                                this.jump_to_line(target_line, cx);
                                                cx.notify();
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                            }),
                    );
                }
                row_els.push(card.into_any_element());
            }
        }

        // Preview-parity container: centered 780px column, no editor chrome.
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("LiveMarkdown");
        if let Some(vim) = self.vim.as_ref() {
            vim.extend_key_context(&mut key_context);
        } else {
            key_context.add(crate::editor::vim::NO_VIM_CONTEXT);
        }
        let vim_action_entity = cx.entity();
        div()
            .id("live-markdown")
            .key_context(key_context)
            .on_action(window.listener_for(&vim_action_entity, Self::vim_change_to_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_1))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_2))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_3))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_4))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_5))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_6))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_7))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_8))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_9))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_delete_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_delete_to_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_end_of_document))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_first_non_whitespace))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_first_non_whitespace_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_half_page_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_half_page_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_indent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_end_of_line))
            .on_action(
                window.listener_for(&vim_action_entity, Self::vim_insert_first_non_whitespace),
            )
            .on_action(window.listener_for(&vim_action_entity, Self::vim_join_lines))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_left))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_matching_bracket))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_next_word_end))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_next_word_start))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_normal_mode))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_object_key_action))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_object_word))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_open_line_above))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_open_line_below))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_outdent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_page_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_page_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_paste_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_paste_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_previous_word_start))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_delete))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_backward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_forward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_jump_mark))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_jump_mark_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_object_around))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_object_inner))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_register))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_replace))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_set_mark))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_yank))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_redo))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_find))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_find_reversed))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_reselect_visual))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_right))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_next))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_prev))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_word_backward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_word_forward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_start_of_document))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_start_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_substitute_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_substitute_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_toggle_case))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_toggle_comment))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_undo))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_delete))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_indent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_outdent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_swap_ends))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_yank))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_bottom))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_middle))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_top))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_yank_line))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key(event, window, cx);
            }))
            // Dead-zone fallback: clicks no row element claimed (margins,
            // card paddings, past-EOL areas) land the cursor on the nearest
            // line. Runs after every row handler (registration order), so
            // claimed clicks never reach it.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.on_fallback_mouse_down(event, window, cx);
                }),
            )
            // OS 文件拖拽投放：图片文件导入 assets 并插入引用（Typora parity）。
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                if this.read_only {
                    return;
                }
                if this.drop_image_files(paths.paths(), cx) {
                    this.after_edit(cx);
                }
            }))
            // 图片拖拽缩放：拖动中实时更新预览宽度，松手（落在视图内）改写源。
            .on_drag_move::<ImageResizeDrag>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ImageResizeDrag>, _window, cx| {
                    this.update_image_resize(event.event.position, cx);
                },
            ))
            .on_drop(cx.listener(|this, _drag: &ImageResizeDrag, _window, cx| {
                this.finish_image_resize(cx);
            }))
            .on_action(cx.listener(|this, _: &Copy, _window, cx| {
                if let Some(t) = this.selected_source_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(t));
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _window, cx| {
                this.edit(cx, |m| m.select_all());
                cx.notify();
            }))
            .flex()
            .justify_center()
            .size_full()
            .overflow_hidden()
            .bg(editor_bg)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pt_8()
                            .pb_2()
                            .h_full()
                            .overflow_hidden()
                            // 查找面板 / slash 菜单 / 状态条跟随自定义阅读窄栏
                            //（默认 780px 居中）；正文行各自决定宽度，见下面的
                            // 「全宽」包装。文档级全宽时三者同样铺满。
                            .when_some(self.search_panel.clone(), |this, panel| {
                                let rw = self.reading_width;
                                this.child(if wide_doc {
                                    wide_row(center_narrow(panel.into_any_element(), rw))
                                } else {
                                    center_narrow(panel.into_any_element(), rw)
                                })
                            })
                            .child({
                                let rw = self.reading_width;
                                let menu_ent = cx.entity();
                                let menu_ro = self.read_only;
                                let menu_has_sel = self.buffer.selection().is_some();
                                div()
                                    .relative()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("live-markdown-content")
                                            .debug_selector(|| "live-markdown-content".into())
                                            .text_size(style.base_text_style.font_size)
                                            .font_family(style.base_text_style.font_family.clone())
                                            .font_weight(style.base_text_style.font_weight)
                                            .line_height(style.paragraph_line_height_value())
                                            .flex()
                                            .flex_col()
                                            .w_full()
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scroll()
                                            // **必须限制到 y 轴。** gpui 的滚动监听
                                            // （`div.rs` 的 `paint_scroll_listener`）
                                            // 在「只开一个轴且未限制轴」时会把**另一个
                                            // 轴**的增量喂给本轴：这里只开 y，于是触控板
                                            // 横扫的 x 分量被当成纵向增量——用户看到的是
                                            // 「左右滑动文档内容却上下滚」。开了限制后，
                                            // 手势按起始主导轴锁定，横滑不再纵向滚动。
                                            .restrict_scroll_to_axis()
                                            .track_scroll(&self.scroll)
                                            // 每行一个包装：默认居中在自定义阅读窄栏里，
                                            // 「全宽」块（`wide_rows`）占满编辑器宽度。
                                            // 文档级全宽时**所有行**都走全宽包装。
                                            .children(row_els.into_iter().enumerate().map(
                                                move |(ix, el)| {
                                                    let el = if let Some(active) =
                                                        focus_active_el_ix
                                                        && active != ix
                                                    {
                                                        div()
                                                            .opacity(0.3)
                                                            .child(el)
                                                            .into_any_element()
                                                    } else {
                                                        el
                                                    };
                                                    if table_rows.contains(&ix) {
                                                        div()
                                                            .w_full()
                                                            .flex_shrink_0()
                                                            .when(wide_doc, |this| this.px_4())
                                                            .when(!wide_doc, |this| this.px_8())
                                                            .debug_selector(|| {
                                                                "live-table-row".into()
                                                            })
                                                            .child(el)
                                                            .into_any_element()
                                                    } else if wide_doc || wide_rows.contains(&ix) {
                                                        wide_row(el)
                                                    } else {
                                                        center_narrow(el, rw)
                                                    }
                                                },
                                            )),
                                    )
                                    // 纵向滚动条：贴内容区右缘的覆盖层（与代码编辑器
                                    // 同款）。挂在滚动容器**外面** —— 挂进内容里会跟着
                                    // 内容一起滚走。
                                    .child(
                                        div()
                                            .id("live-vscroll-bar")
                                            .debug_selector(|| "live-vscroll-bar".into())
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .right_0()
                                            .w(BAR_THICKNESS)
                                            .child(scroll_bar(
                                                gpui::Axis::Vertical,
                                                v_state,
                                                self.scroll.clone(),
                                                ui.border.opacity(0.7),
                                                ui.border_strong,
                                                // 只认 thumb：轨道压在内容右缘，
                                                // 轨道点击会把「点行尾」吃掉。
                                                false,
                                            )),
                                    )
                                    .context_menu("live-body-menu", move |menu, _window, _cx| {
                                        body_context_menu(menu, menu_ent.clone(), menu_ro, menu_has_sel)
                                    })
                            })
                            .when(self.stats_popover_open, |this| {
                                let stats = export::compute_stats(&self.buffer.text());
                                let pop = div()
                                    .id("live-stats-popover")
                                    .debug_selector(|| "live-stats-popover".into())
                                    .absolute()
                                    .bottom(px(36.))
                                    .left(px(32.))
                                    .w(px(268.))
                                    .p(px(12.))
                                    .rounded(px(10.))
                                    .bg(ui.panel_background)
                                    .border_1()
                                    .border_color(ui.border_strong)
                                    .shadow_md()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .text_color(ui.text)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .pb(px(4.))
                                            .border_b_1()
                                            .border_color(ui.border.opacity(0.5))
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child("文档统计"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(ui.text_muted)
                                                    .child(format!("约 {} 分钟阅读", stats.reading_minutes)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("词数"))
                                            .child(format!("{}", stats.words)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("字符（不含空白）"))
                                            .child(format!("{}", stats.chars_without_spaces)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("字符（含空白）"))
                                            .child(format!("{}", stats.chars_with_spaces)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("段落 / 行数"))
                                            .child(format!("{} 段 · {} 行", stats.paragraphs, stats.lines)),
                                    )
                                    .child(
                                        div()
                                            .pt(px(6.))
                                            .mt(px(2.))
                                            .border_t_1()
                                            .border_color(ui.border.opacity(0.5))
                                            .flex()
                                            .flex_row()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .id("live-stats-export-html")
                                                    .flex_1()
                                                    .py(px(4.))
                                                    .rounded(px(6.))
                                                    .bg(editor_surface)
                                                    .hover(|s| s.bg(editor_hover))
                                                    .cursor_pointer()
                                                    .text_center()
                                                    .text_size(px(11.))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.stats_popover_open = false;
                                                            this.export_html(cx);
                                                            cx.notify();
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .child("导出 HTML"),
                                            )
                                            .child(
                                                div()
                                                    .id("live-stats-export-pdf")
                                                    .flex_1()
                                                    .py(px(4.))
                                                    .rounded(px(6.))
                                                    .bg(editor_surface)
                                                    .hover(|s| s.bg(editor_hover))
                                                    .cursor_pointer()
                                                    .text_center()
                                                    .text_size(px(11.))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.stats_popover_open = false;
                                                            this.export_pdf(cx);
                                                            cx.notify();
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .child("导出 PDF"),
                                            ),
                                    );
                                this.child(pop)
                            })
                            .child(if wide_doc {
                                wide_row(status.into_any_element())
                            } else {
                                center_narrow(status.into_any_element(), self.reading_width)
                            }),
                    ),
            )
            .when_some(outline_panel, |this, panel| this.child(panel))
            .when_some(code_lang_overlay, |this, menu| this.child(menu))
            .when_some(slash_overlay, |this, bar| this.child(bar))
            .when_some(suggest_overlay, |this, bar| this.child(bar))
            .when_some(selection_toolbar, |this, bar| this.child(bar))
            .when_some(image_resize_preview, |this, el| this.child(el))
            .when_some(self.render_lightbox_overlay(cx), |this, el| this.child(el))
    }
}

/// 把一行元素居中放进自定义阅读窄栏（默认 780px，可在设置中调整 560–1400px）。
pub(super) fn center_narrow(el: gpui::AnyElement, reading_width: f32) -> gpui::AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(reading_width.clamp(560.0, 1400.0)))
                .px_8()
                .child(el),
        )
        .into_any_element()
}

/// 把一行元素铺满编辑器宽度（「全宽」版式）。
///
/// 与逐块「全宽」（表格 / mermaid 卡片）同一套包装：`px_4` 留出与窄栏
/// `px_8` 相称的呼吸空间。文档级全宽时所有行都走这里。
pub(super) fn wide_row(el: gpui::AnyElement) -> gpui::AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .px_4()
        .debug_selector(|| "live-wide-row".into())
        .child(el)
        .into_any_element()
}
