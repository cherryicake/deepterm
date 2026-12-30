use super::*;

impl Terminal {
    fn mark_viewport_fully_dirty(
        dirty_rows: &mut Vec<bool>,
        dirty_row_bounds: &mut Vec<Option<(usize, usize)>>,
        num_rows: usize,
        num_cols: usize,
    ) {
        dirty_rows.clear();
        dirty_rows.resize(num_rows, true);
        dirty_row_bounds.clear();
        if num_cols == 0 {
            dirty_row_bounds.resize(num_rows, None);
        } else {
            dirty_row_bounds.resize(num_rows, Some((0, num_cols.saturating_sub(1))));
        }
    }

    /// 对整个视口重建快照：铺满 `cells` 并据此重算 `row_ranges`。
    ///
    /// `Full` damage（滚动 / resize / 清屏…）与几何变化都走这里；增量路径
    /// 只覆盖脏行、不碰这两个缓冲，所以这段逻辑必须保持「全量且自洽」。
    fn rebuild_viewport_snapshot<'a>(
        cells: &mut Vec<IndexedCell>,
        row_ranges: &mut Vec<(usize, usize)>,
        display_iter: impl Iterator<
            Item = alacritty_terminal::grid::Indexed<&'a alacritty_terminal::term::cell::Cell>,
        >,
        num_rows: usize,
    ) {
        let estimated_size = display_iter.size_hint().0;
        cells.clear();
        if cells.capacity() < estimated_size {
            cells.reserve(estimated_size);
        }

        cells.extend(display_iter.map(|ic| {
            // `hyperlink()` is an `Arc` clone (no string allocation); the
            // `id`/`uri` strings are only materialized when grouping ranges
            // for hover hit-testing while the link modifier is held.
            IndexedCell {
                point: ic.point,
                cell: PackedCell::from(ic.cell),
                zerowidth: packed_zerowidth(ic.cell),
                hyperlink: ic.cell.hyperlink(),
            }
        }));

        row_ranges.clear();
        row_ranges.reserve(num_rows.max(cells.len() / 4));
        let mut start = 0usize;
        while start < cells.len() {
            let line = cells[start].point.line;
            let mut end = start + 1;
            while end < cells.len() && cells[end].point.line == line {
                end += 1;
            }
            row_ranges.push((start, end));
            start = end;
        }
    }

    /// 刷新 `last_content` 快照；返回 false 表示没拿到网格锁、快照未更新
    /// （调用方应保持 `content_dirty`，下一帧再试）。
    pub(super) fn update_last_content(&mut self, force_full_damage: bool) -> bool {
        // 渲染侧不排队等网格锁。
        //
        // `Term` 由 `FairMutex` 保护，读线程解析一个 chunk 时会先拿 `lease()`
        // 占住 `next`，再持 `data` 直到 `MAX_LOCKED_READ`（64 KiB）喂完。UI
        // 线程若用公平的 `lock()`，就得排在那个 lease 后面——一个 pane 的写
        // 入速度会直接绑住整个窗口的帧率（同一 UI 线程要画所有 pane）。
        //
        // 所以先 `try_lock_unfair()` 抄近路（不排队、不阻塞）。拿不到说明读
        // 线程正在写网格，此时**本轮跳过**快照刷新：`content_dirty` 保持置位，
        // 下一个事件循环的 `sync()` 会再试一次，屏幕上最坏只是少画一帧——
        // 与 tty7 在 `TerminalElement::build_grid` 里的取舍同源。
        //
        // 连续跳过的次数有上限（[`MAX_SNAPSHOT_LOCK_SKIPS`]）：持续大流量下
        // 读线程喂完一个 chunk 就立刻回来重取锁，`try_lock_unfair` 可能一次次
        // 落空，屏幕就再也不更新了。超限后退回公平锁——它确实会排在 lease
        // 后面，但 lease 只在喂一个 chunk（最多 64 KiB）期间持有，代价有界，
        // 换来的是「画面一定跟得上」。
        //
        // 例外是 `force_full_damage`：resize / 主题换色这类路径要求快照与网格
        // 立刻一致（否则会拿旧尺寸的内容去配新网格），所以拿不到锁时它**不跳过**，
        // 而是退回公平锁排队。注意它并非「总是排队」——首选仍是上面的非阻塞
        // `try_lock_unfair`，只有在抢不到时才走到 `self.term.lock()`。
        let mut term = match self.term.try_lock_unfair() {
            Some(term) => {
                self.snapshot_lock_skips = 0;
                term
            }
            None if force_full_damage => self.term.lock(),
            None if self.snapshot_lock_skips >= MAX_SNAPSHOT_LOCK_SKIPS => self.term.lock(),
            None => {
                self.snapshot_lock_skips += 1;
                return false;
            }
        };

        // Collect damage info while we hold the lock, before resetting.
        let num_rows = self.terminal_bounds.num_lines();
        let num_cols = self.terminal_bounds.num_columns();
        // `Full` damage（滚动、resize、模式切换、清屏…）意味着视口里没有一行
        // 可以信任，必须整体重建快照；`Partial` 则只列出真正变过的行。
        let full_damage;
        if force_full_damage {
            // 在重置前先消费掉待处理的 damage，这样即使我们将强制进行
            // 全量失效，内部的 damage 追踪器状态也能保持一致。
            let _ = term.damage();
            full_damage = true;
            Self::mark_viewport_fully_dirty(
                &mut self.dirty_rows,
                &mut self.dirty_row_bounds,
                num_rows,
                num_cols,
            );
        } else {
            let damage = term.damage();
            self.dirty_rows.clear();
            self.dirty_row_bounds.clear();
            match damage {
                TermDamage::Full => {
                    full_damage = true;
                    Self::mark_viewport_fully_dirty(
                        &mut self.dirty_rows,
                        &mut self.dirty_row_bounds,
                        num_rows,
                        num_cols,
                    );
                }
                TermDamage::Partial(iter) => {
                    full_damage = false;
                    self.dirty_rows.resize(num_rows, false);
                    self.dirty_row_bounds.resize(num_rows, None);
                    for line_damage in iter {
                        let row = line_damage.line;
                        if row < num_rows {
                            self.dirty_rows[row] = true;
                            self.dirty_row_bounds[row] =
                                Some((line_damage.left, line_damage.right));
                        }
                    }
                }
            }
        }
        term.reset_damage();

        let content = term.renderable_content();
        let display_offset = content.display_offset;
        // 先拷贝 mode：快照结束、锁释放后还要用它补检焦点上报跳变。
        let mode = content.mode;

        // ── 视口快照：只有 `Partial` damage 时按行增量刷新 ──────────────────
        //
        // 旧实现每帧对**整个视口**（默认 80×24 = 1920 格，大窗口更多）重新
        // 构造 `IndexedCell`（每格 56 字节，含一次 `Arc` 克隆），即使只有一行
        // 变过。打字 / 回显这种稳态场景下，每帧的绝大部分工作都是白做的。
        //
        // 增量成立的前提由 alacritty 的 damage 语义保证：任何会让**视口整体
        // 错位**的操作（`scroll_display`、resize、`scroll_up_relative` /
        // `scroll_down_relative`、清屏、模式切换）都会 `mark_fully_damaged()`，
        // 于是我们只会看到 `TermDamage::Full`，走整体重建。`Partial` 因此
        // 意味着「只有这些行变了，且它们仍在原来的视口行号上」。
        //
        // 另外必须守住的两条：
        // - `display_offset` 变了必然是全量（同上，`scroll_display` 已置 Full），
        //   这里仍显式比对一次，作为不依赖上游实现的自身防线；
        // - 视口行列数变了（resize 的 reflow 可能早于 damage 被观察）同样是
        //   全量，否则行切片长度会对不上。
        let size_changed = self.last_content.cols != num_cols || self.last_content.rows != num_rows;
        let offset_changed = self.last_content.display_offset != display_offset;
        let geometry_changed = size_changed || offset_changed;
        let rebuild_all = full_damage || geometry_changed;
        // 部分帧若走了兜底全量重建，行切片也可能整体变了；行指纹需全量重算。
        let mut snapshot_rebuilt_all = rebuild_all;

        // 全量重建前留下上一帧的行指纹，用于识别“滚动位移”；部分更新
        // 只更新脏行，未变行沿用上一帧指纹。
        let previous_row_hashes = std::mem::take(&mut self.last_content.row_hashes);

        let cells = &mut self.last_content.cells;
        let row_ranges = &mut self.last_content.row_ranges;

        if rebuild_all {
            Self::rebuild_viewport_snapshot(cells, row_ranges, content.display_iter, num_rows);
            #[cfg(test)]
            {
                self.snapshot_cells_built += cells.len() as u64;
            }
        } else if row_ranges.len() == num_rows {
            // 行切片长度与视口行数一致 → 原地覆盖变过的行，其余保持不动。
            // 每行的 grid 行号由 display_offset 与行下标唯一确定，与整体重建
            // 得到的 `IndexedCell::point.line` 完全一致。
            #[cfg(test)]
            {
                self.incremental_snapshot_count += 1;
            }
            for (row_idx, (start, end)) in row_ranges.iter_mut().enumerate() {
                if !self.dirty_rows.get(row_idx).copied().unwrap_or(false) {
                    continue;
                }
                let line = alacritty_terminal::index::Line(row_idx as i32 - display_offset as i32);
                let cols = (*end - *start).min(num_cols);
                #[cfg(test)]
                {
                    self.snapshot_cells_built += cols as u64;
                }
                for col in 0..cols {
                    let point = AlacPoint::new(line, Column(col));
                    let cell = &term.grid()[point];
                    cells[*start + col] = IndexedCell {
                        point,
                        cell: PackedCell::from(cell),
                        zerowidth: packed_zerowidth(cell),
                        hyperlink: cell.hyperlink(),
                    };
                }
            }
        } else {
            // 兜底：行切片长度与视口行数不一致。按上面的论证这条路径**不可达**
            // （几何变化必然伴随 `Full` damage，已被 `rebuild_all` 拦下），
            // 全量测试也确实走不到它。保留它是为了让「不变量万一被上游改动
            // 打破」时退化成正确但慢的全量重建，而不是切片越界 panic。
            // 测试靠 `corrupt_row_ranges_for_test` 人为破坏不变量进来——防御性
            // 代码若从不执行，就无法证明它真能兜住。
            #[cfg(test)]
            {
                self.snapshot_fallback_count += 1;
            }
            Self::rebuild_viewport_snapshot(cells, row_ranges, content.display_iter, num_rows);
            snapshot_rebuilt_all = true;
            #[cfg(test)]
            {
                self.snapshot_cells_built += cells.len() as u64;
            }
        }

        // 行指纹：全量帧用于识别滚动位移（把整行缓存平移复用）；部分帧只
        // 更新真正重建过的脏行，未变行沿用上一帧指纹（内容没变，指纹不变）。
        let (row_hashes, scroll_shift) = if rebuild_all {
            // 复用 scratch 缓冲区：全量 damage（滚动/批量输出）每帧都会走到
            // 这里，旧实现每次都 `Vec::with_capacity` 新建一份。
            let mut hashes = std::mem::take(&mut self.row_hash_scratch);
            hashes.clear();
            hashes.reserve(row_ranges.len());
            for (start, end) in row_ranges.iter() {
                hashes.push(row_content_hash(&cells[*start..*end]));
            }
            // 只有视口行列变化时不能复用；display_offset 变化（用户滚动）
            // 正是行缓存平移最该生效的场景。
            let shift = if size_changed {
                0
            } else {
                detect_scroll_shift(&previous_row_hashes, &hashes)
            };
            // 上一帧的 Vec 归还给 scratch，与 `last_content.row_hashes`
            // 交替使用，稳态下不再分配。
            self.row_hash_scratch = previous_row_hashes;
            (hashes, shift)
        } else {
            // 部分更新复用上一帧的 Vec，保证「无变化帧零分配」仍然成立。
            //
            // 只有 `dirty_rows` 标记的行内容变过（alacritty 的 Partial
            // damage 语义保证其余行未移动），所以只需重算这些行的指纹；
            // 旧实现每次输出都重算整个视口，大窗口 / 高频输出下是纯浪费。
            let mut hashes = previous_row_hashes;
            let recompute_all = snapshot_rebuilt_all || hashes.len() != row_ranges.len();
            if recompute_all {
                hashes.clear();
                hashes.reserve(row_ranges.len());
            }
            for (row_idx, (start, end)) in row_ranges.iter().enumerate() {
                if recompute_all || self.dirty_rows.get(row_idx).copied().unwrap_or(false) {
                    let hash = row_content_hash(&cells[*start..*end]);
                    if recompute_all {
                        hashes.push(hash);
                    } else {
                        hashes[row_idx] = hash;
                    }
                    #[cfg(test)]
                    {
                        self.snapshot_rows_hashed += 1;
                    }
                }
            }
            (hashes, 0)
        };
        self.last_content.row_hashes = row_hashes;
        self.last_content.scroll_shift = scroll_shift;

        self.last_content.cursor = content.cursor.point;
        let cursor_grid_cell: &alacritty_terminal::term::cell::Cell =
            &term.grid()[content.cursor.point];
        self.last_content.cursor_cell = PackedCell::from(cursor_grid_cell);
        // 获取光标形状 - 用于光标委托机制
        // 当光标形状为Hidden时，终端不渲染光标，由应用程序自己处理
        self.last_content.cursor_shape = content.cursor.shape;
        self.last_content.display_offset = content.display_offset;
        self.last_content.mode = content.mode;
        self.last_content.cols = self.terminal_bounds.num_columns();
        self.last_content.rows = self.terminal_bounds.num_lines();
        // Cache line counts while we already hold the lock (avoids extra mutex grabs per frame)
        self.last_content.total_lines = term.total_lines();
        self.last_content.viewport_lines = term.screen_lines();
        // Resolve the current selection range now that the lock is held, so the
        // render path can read it from `last_content` instead of acquiring the
        // term lock a second time per frame.
        self.last_content.selection_range = term.selection.as_ref().and_then(|s| s.to_range(&term));
        // 调色板快照：OSC 4/10/11/12 改色 / 重置与主题切换都在此同步到渲染路径。
        // 绝大多数帧颜色没变，先在栈上比较再决定是否重算指纹；`from_colors`
        // 本身只是一次 269 项拷贝，直接比较比每帧重新哈希便宜。
        let palette =
            crate::terminal::mappings::colors::TerminalPalette::from_colors(term.colors());
        if palette != self.last_content.palette {
            self.last_content.palette_hash = palette.hash_u64();
            self.last_content.palette = palette;
        }

        // 链接（URL / OSC8 / 文件路径）不再随每帧输出维护缓存：
        // 消费方只有 hover 命中测试，按需用 `last_content.cells` 现算，
        // 既不会因为「缓存由过期快照重建」而认错，也省掉了每帧扫描。

        // Wakeup 时抢不到锁而推迟的焦点模式检查，在这里补上（此时锁在手，
        // 但报告只读快照，不会二次加锁）。
        drop(term);
        if self.focus_check_pending {
            self.apply_focus_mode(mode);
        }

        // 快照已与本帧的网格对齐（调用方据此清除 `content_dirty`）。
        true
    }

    pub fn sync(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.sync_inner(_cx);
    }

    /// 测试 / 基准专用：无 Window 的 sync。
    ///
    /// [`Terminal::sync`] 不使用 Window 参数，本入口让内存测量测试
    /// （TestAppContext 无元素绘制）也能驱动完整快照路径。
    #[doc(hidden)]
    pub fn sync_for_test(&mut self, cx: &mut Context<Self>) {
        self.sync_inner(cx);
    }

    /// 测试专用：强制走一次**整体重建**的视口快照。
    ///
    /// 供增量快照的平价测试当参考实现——两条路径是同一函数里的两个分支，
    /// 所以比对的是真实代码的等价性。
    #[doc(hidden)]
    pub fn full_snapshot_for_test(&mut self) {
        let _ = self.update_last_content(true);
    }

    /// 测试专用：增量快照分支被真正走过的次数。
    ///
    /// 平价测试必须证明它比的是「增量 vs 全量」，而不是「全量 vs 全量」——
    /// 否则测试会在增量路径彻底失效时依然全绿。这个计数器让那种失效可见。
    #[cfg(test)]
    pub fn incremental_snapshot_count_for_test(&self) -> u64 {
        self.incremental_snapshot_count
    }

    /// 测试专用：网格锁句柄，供饥饿测试人为占住锁。
    #[cfg(test)]
    pub fn term_lock_for_test(&self) -> Arc<FairMutex<Term<ZedListener>>> {
        self.term.clone()
    }

    /// 测试专用：把整屏文字拼出来（用于断言"内容真的画出来了"）。
    #[cfg(test)]
    pub fn screen_text_for_test(&self) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        let mut out = String::new();
        for row in 0..grid.screen_lines() {
            for col in 0..grid.columns() {
                out.push(
                    grid[alacritty_terminal::index::Line(row as i32)]
                        [alacritty_terminal::index::Column(col)]
                    .c,
                );
            }
            out.push('\n');
        }
        out
    }

    /// 测试专用：置位内容脏标记，模拟「读线程送来了新输出」。
    #[cfg(test)]
    pub fn mark_content_dirty_for_test(&mut self) {
        self.content_dirty = true;
    }

    /// 测试专用：快照是否仍待刷新。
    #[cfg(test)]
    pub fn content_dirty_for_test(&self) -> bool {
        self.content_dirty
    }

    /// 测试专用：累计重建了多少个 `IndexedCell`。
    ///
    /// 这是增量快照收益的**确定性**度量——不受机器负载影响，比 wall-clock
    /// 更能说明「每帧少做多少工作」。
    #[cfg(test)]
    pub fn snapshot_cells_built_for_test(&self) -> u64 {
        self.snapshot_cells_built
    }

    /// 测试专用：累计重算了多少行指纹。
    #[cfg(test)]
    pub fn snapshot_rows_hashed_for_test(&self) -> u64 {
        self.snapshot_rows_hashed
    }

    /// 测试专用：立刻应用挂起的 resize（绕过 25ms 合并定时器）。
    #[cfg(test)]
    pub fn apply_pending_resize_for_test(&mut self, cx: &mut Context<Self>) {
        self.apply_pending_resize(false, cx);
    }

    /// 测试专用：人为破坏「`row_ranges.len() == 视口行数`」这个不变量，
    /// 逼 [`Terminal::update_last_content`] 走兜底的全量重建分支。
    ///
    /// 该分支在生产路径上不可达（几何变化必然伴随 `Full` damage，已被
    /// `rebuild_all` 拦下），但它存在的意义正是「万一上游改动打破了不变量，
    /// 退化成正确但慢的全量重建，而不是切片越界 panic」。防御性代码若从不
    /// 被执行，就无法证明它真的能兜住——这个钩子让测试能真的走进去。
    #[cfg(test)]
    pub fn corrupt_row_ranges_for_test(&mut self) {
        // 丢掉最后一行切片：`len()` 与视口行数不再相等，但剩余切片仍然
        // 自洽（不会越界），这样兜底分支能顺利重建而不是先 panic。
        self.last_content.row_ranges.pop();
    }

    /// 测试专用：当前行切片数量（配合 `corrupt_row_ranges_for_test` 断言）。
    #[cfg(test)]
    pub fn row_range_count_for_test(&self) -> usize {
        self.last_content.row_ranges.len()
    }

    /// 测试专用：兜底全量重建分支的命中次数。
    #[cfg(test)]
    pub fn snapshot_fallback_count_for_test(&self) -> u64 {
        self.snapshot_fallback_count
    }

    fn sync_inner(&mut self, cx: &mut Context<Self>) {
        if self.content_dirty {
            // 拿不到网格锁时快照**保持旧值**、`content_dirty` 保持置位：这一帧
            // 用上一帧的内容画，稍后再试。屏幕最多晚一帧，但整个窗口不会被
            // 某个 pane 的读线程拖住。
            if self.update_last_content(false) {
                self.content_dirty = false;
                self.snapshot_retry_task = None;
            } else {
                self.schedule_snapshot_retry(cx);
            }
        } else {
            // Nothing changed this frame – tell the element all rows are clean.
            self.dirty_rows.fill(false);
            self.dirty_row_bounds.fill(None);
            // Content is unchanged, but the selection may still have moved
            // (e.g. a drag via `update_selection` does not set `content_dirty`).
            // Refresh the cached selection range so the render path's read from
            // `last_content.selection_range` stays accurate without an extra
            // lock grab there.
            if self.selection_phase != SelectionPhase::Ended {
                let term = self.term.lock();
                self.last_content.selection_range =
                    term.selection.as_ref().and_then(|s| s.to_range(&term));
            }
        }
    }

    /// 排一个补帧任务，确保跳过快照刷新后**一定**还会再 `sync` 一次。
    ///
    /// 为什么不能只依赖「下一个事件循环」：`sync` 的唯一调用点是元素
    /// `prepaint`，而 GPUI 不按 vsync 空转。若这次跳过之后不再有新输出，
    /// 就再没有任何东西会驱动一帧——`content_dirty` 永久置位、画面停在旧内容
    /// 上。触发条件并不罕见：读线程退出前的 drain、SSH 断连、`ChildExit`
    /// 这类「最后一次唤醒」只要撞上被占住的锁就会中招。
    ///
    /// 也不能靠 `cx.notify()` / `Window::refresh()`：两者在 prepaint 期间都
    /// 不排队新帧（`Window::refresh` 只在 `draw_phase == None` 时生效，
    /// `notify` 在绘制中只标脏当前帧）。所以用一个短定时器绕开绘制阶段，
    /// 代价是跳帧时多一次 8ms 的定时器。
    ///
    /// 已有任务在跑时不重复排：持续跳过只需一个在途任务，它每次唤醒都会再排，
    /// 直到某一帧真的把快照刷完。
    fn schedule_snapshot_retry(&mut self, cx: &mut Context<Self>) {
        if self.snapshot_retry_task.is_some() {
            return;
        }
        self.snapshot_retry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SNAPSHOT_RETRY_DELAY).await;
            let _ = this.update(cx, |terminal, cx| {
                terminal.snapshot_retry_task = None;
                if terminal.content_dirty {
                    // 直接重试一次快照；仍然拿不到锁就再排下一个补帧。
                    if terminal.update_last_content(false) {
                        terminal.content_dirty = false;
                    } else {
                        terminal.schedule_snapshot_retry(cx);
                    }
                    // 让渲染层重新跑一遍 prepaint，把新快照画出来。
                    cx.notify();
                }
            });
        }));
    }

    /// Returns which viewport rows (0 = top) changed since the last `sync()`.
    pub fn dirty_rows(&self) -> &[bool] {
        &self.dirty_rows
    }

    /// Returns viewport-row damage bounds `(left, right)` for the last `sync()`.
    pub fn dirty_row_bounds(&self) -> &[Option<(usize, usize)>] {
        &self.dirty_row_bounds
    }

    /// 返回视图行 damage 上界与「图像是否变化」。
    ///
    /// 图像渲染必须知道自上一帧以来图像集合是否变过：网格 damage 只覆盖
    /// 文字，而 Kitty 图像的插入/删除往往不伴随任何文字变化（例：`a=d` 删除
    /// 一条不占格的图像），此时若只看 `dirty_rows` 就不会重绘，屏幕上会残留
    /// 已删除的图像。
    pub fn take_kitty_damage(&mut self) -> bool {
        let changed = self.kitty_generation != self.last_kitty_generation;
        self.last_kitty_generation = self.kitty_generation;
        changed
    }

    /// 只读访问 Kitty 图像存储（渲染层用）。
    ///
    /// 回调形式：持锁期间不要再去取 `term` 锁——本地终端的读线程会长时间
    /// 持有 `term` 并最终申请图像存储锁，反向加锁会形成死锁环路。
    pub fn with_kitty_storage<R>(&self, f: impl FnOnce(&KittyStorage) -> R) -> R {
        self.images.with_storage(f)
    }

    /// 图像存储的共享句柄。
    ///
    /// 渲染层需要「先释放对 `Terminal` 实体的借用，再自行加锁」——因为
    /// 纹理创建要走 GPUI 的 `App`，而带着 `Entity` 借用去调 GPUI 会造成
    /// 借位冲突。拿到 `Arc` 后调用方可以脱开实体自行 `lock`。
    pub fn images_handle(&self) -> std::sync::Arc<std::sync::Mutex<KittyStorage>> {
        self.images.storage()
    }

    /// 当前图像集合代际（测试/诊断用）。
    pub fn kitty_generation(&self) -> u64 {
        self.kitty_generation
    }

    /// 推进所有正在播放的 Kitty 动画帧，返回距下一次换帧的毫秒数。
    ///
    /// 渲染层每构建一帧调用一次（`now_ms` 用与其它调用同一单调时钟），并按
    /// 返回值安排一次唤醒——这就是动画唯一的驱动来源，不存在后台线程。
    /// 换帧会 bump 图像代际，因此这里同步 `kitty_generation`，让
    /// [`Terminal::take_kitty_damage`] 在下次 prepaint 认出"需要重绘"。
    pub fn animation_tick(&mut self, now_ms: u64) -> Option<u64> {
        let delay = self.images.with_storage_mut(|storage| {
            crate::terminal::kitty::render::animation_tick(storage, now_ms)
        });
        // 换帧等价于"图像集合变了"：代际一变，渲染层就会失效纹理并全量重绘。
        self.sync_kitty_state();
        delay
    }

    /// 一次输入写入是否是用户在要求 agent 停下：裸 <kbd>Esc</kbd> 或
    /// <kbd>Ctrl+C</kbd>，含 kitty 键盘协议与 xterm `modifyOtherKeys` 编码
    /// （TUI 常把终端切到那两种模式）。
    ///
    /// 只有**整段写入**都恰好是这个键才算——按键总是单独到达，而一次粘贴
    /// 里恰好含 `0x03` 不是按键。
    ///
    /// Grok Build 是例外：它的 Esc 会让回合继续跑，把它当中断会把还在工作的
    /// 回合判成结束。
    fn is_interrupt_write(&self, data: &[u8]) -> bool {
        let Some(agent) = self.foreground_agent else {
            return false;
        };
        match data {
            // 裸 Esc。
            b"\x1b" => return agent != CLIAgent::Grok,
            // 裸 Ctrl+C：legacy 编码或 kitty 的 Ctrl+C（CSI 99;5u 的简写形式）。
            b"\x03" | b"\x1b[27;5;99~" => return true,
            _ => {}
        }
        // kitty 键盘协议 / modifyOtherKeys：CSI <code>;<mods>[:<event>]u。
        let Some(body) = data
            .strip_prefix(b"\x1b[")
            .and_then(|b| b.strip_suffix(b"u"))
            .and_then(|b| std::str::from_utf8(b).ok())
        else {
            return false;
        };
        let mut fields = body.split(';');
        let code = fields
            .next()
            .and_then(|f| f.split(':').next())
            .and_then(|c| c.parse::<u32>().ok());
        let mut modifiers = fields.next().unwrap_or("1").split(':');
        let mods = modifiers
            .next()
            .and_then(|m| m.parse::<u32>().ok())
            .unwrap_or(1);
        // 只认按下（event 1）；缺失视为按下。
        let event = modifiers.next().map_or(Some(1), |e| e.parse::<u32>().ok());
        if event != Some(1) {
            return false;
        }
        // Caps Lock / Num Lock 搭在掩码里但不改变按键本身。
        const LOCKS: u32 = 64 | 128;
        match (code, mods.saturating_sub(1) & !LOCKS) {
            (Some(27), 0) => agent != CLIAgent::Grok,
            (Some(99), 4) => true,
            _ => false,
        }
    }

    /// 记下用户按了打断键，等待一个宽限窗再下结论。
    ///
    /// 真报了中断的 agent（Kimi 的 `Interrupt`、与按键赛跑的 `Stop`）会在窗内
    /// 发事件，那时 [`Self::apply_agent_events`] 会清掉这个 pending；窗过了还
    /// 没事件，才由 [`Self::settle_agent_interrupt`] 推断回合结束。
    fn note_interrupt_key(&mut self) {
        self.agent_interrupt_pending = Some(std::time::Instant::now());
    }

    /// 宽限窗过后仍无事件：把回合判成已结束。
    ///
    /// 由 `TerminalView` 的定时器驱动（见 [`AGENT_INTERRUPT_SETTLE`]）。
    pub fn settle_agent_interrupt(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.agent_interrupt_pending else {
            return;
        };
        if pending.elapsed() < AGENT_INTERRUPT_SETTLE {
            return;
        }
        self.agent_interrupt_pending = None;
        let before = self.agent_session.clone();
        if let Some(session) = self.agent_session.as_mut() {
            session.assume_interrupted();
        }
        if self.agent_session != before {
            cx.emit(Event::AgentChanged);
        }
    }

    /// 放弃一个静默过久的回合（见 [`AgentSessionState::assume_stale`]）。
    ///
    /// 同样由 `TerminalView` 的定时器驱动。阈值远大于任何真实回合的安静
    /// 段：每个工具跑完、每次权限询问都会重置计时。
    pub fn expire_stale_agent(&mut self, cx: &mut Context<Self>) {
        let working = self
            .agent_session
            .as_ref()
            .is_some_and(|s| s.status == crate::agent::AgentStatus::Working);
        if !working {
            return;
        }
        let Some(since) = self.agent_last_event else {
            // 从未收到过事件（跨视图带入的 session）：从现在起算，给一次机会。
            self.agent_last_event = Some(std::time::Instant::now());
            return;
        };
        if since.elapsed() < AGENT_STALE_AFTER {
            return;
        }
        let before = self.agent_session.clone();
        if let Some(session) = self.agent_session.as_mut() {
            session.assume_stale();
        }
        if self.agent_session != before {
            cx.emit(Event::AgentChanged);
        }
    }

    /// 是否有待处理的 agent 计时器工作（宽限窗或静默过期）。
    ///
    /// 供 `TerminalView` 决定要不要起定时器：两者都没有时不空转。
    pub fn has_pending_agent_timers(&self) -> bool {
        self.agent_interrupt_pending.is_some()
            || self
                .agent_session
                .as_ref()
                .is_some_and(|s| s.status == crate::agent::AgentStatus::Working)
    }

    /// 下一次 agent 计时器该在多久后醒来：离最近的待办还有一半时间。
    ///
    /// 宽限窗未过时是亚秒级；只剩静默过期时是分钟级。下限 `min` 防止 0 间隔
    /// busy-loop，上限是静默过期本身的 30 分钟天花板。
    ///
    /// 正在输出时有第三个期限：输出窗口的末尾（用来把「正在输出」翻回 false，
    /// 关掉 tab 扫光）。这个期限**不减半**——它是准确时刻而不是预估提前量，
    /// 减半只会让它连续醒十几次才走到。
    pub fn agent_timer_delay(&self, min: Duration) -> Duration {
        let mut wait = AGENT_STALE_AFTER;
        if let Some(pending) = self.agent_interrupt_pending {
            wait = wait.min(AGENT_INTERRUPT_SETTLE.saturating_sub(pending.elapsed()));
        }
        if let Some(since) = self.agent_last_event {
            wait = wait.min(AGENT_STALE_AFTER.saturating_sub(since.elapsed()));
        } else if self
            .agent_session
            .as_ref()
            .is_some_and(|s| s.status == crate::agent::AgentStatus::Working)
        {
            // 从没收到过事件：先醒一次，把静默计时的起点定下来。
            wait = Duration::ZERO;
        }
        // 留一半余量：事件可能比预期早到，早醒一次比晚醒一次好。
        let delay = (wait / 2).max(min).min(AGENT_STALE_AFTER);
        match self.output_stream_remaining(AGENT_STREAM_WINDOW) {
            Some(remaining) => delay.min(remaining.max(min)),
            None => delay,
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        // 用户输入即将进入 PTY：维护输入区锚点（见 input_area_start 文档）。
        // - shell 前台且尚无锚点 → 以当前光标（提示符末尾）为锚点；
        // - 写入回车 → 提示符即将重绘，锚点失效，等待重新捕获。
        //
        // 若 shell 没有上报 OSC 133;B（未注入集成脚本），这条回显锚点路径
        // 就是本地空行判定的唯一依据。
        self.observe_input_state();
        if memchr::memchr2(b'\r', b'\n', data).is_some() {
            self.input_area_start = None;
        }

        // 打断键：起宽限窗，让 agent 有机会先自己报中断。
        if self.is_interrupt_write(data) {
            self.note_interrupt_key();
        }

        if let Some(ref sender) = self.local_sender {
            sender.input(data.to_vec());
            return;
        }

        // 远程终端：通过回调发送到 SSH 通道
        if let Some(ref callback) = self.remote_input_callback {
            callback(data);
        }
    }

    /// 应用程序回写的原始通道（终端查询应答 / 程序注入），**不维护输入区锚点**。
    ///
    /// `write` 是用户输入路径：含 CRLF 时失效锚点（提示符重绘）是其语义的一部分。
    /// 但 ClipboardLoad / PtyWrite / TextAreaSizeRequest / ColorRequest 这类
    /// 应答如果也走 `write`，应答文本中恰含 `\r`（如剪贴板回写任意文本）就会
    /// 误清锚点并把锚点重捕到程序输出末尾，使 `input_line_blank` 在非空行上
    /// 误报 true，导致 `/` 前缀被错误拦截进内建命令。
    pub fn write_raw(&mut self, data: &[u8]) {
        if let Some(ref sender) = self.local_sender {
            sender.input(data.to_vec());
            return;
        }
        if let Some(ref callback) = self.remote_input_callback {
            callback(data);
        }
    }

    /// 当前光标在 grid 中的绝对坐标（与 [`Terminal::input_area_start`] 同一坐标系）。
    pub fn current_cursor_point(&self) -> AlacPoint {
        let term = self.term.lock();
        term.grid().cursor.point
    }

    /// 观察前台状态并维护输入区锚点，返回 shell 是否处于前台。
    ///
    /// - 检测到“程序退出 → shell 回到前台”的转换时，旧锚点指向的提示符
    ///   已经作废（如退出编辑器后的新提示符），需要失效重捕；
    /// - shell 前台且尚无锚点（刚重置 / 首次输入前）时，以当前光标为锚点。
    ///   回显发生前捕获，因此锚点即提示符末尾。
    fn observe_input_state(&mut self) -> bool {
        let fg = self.is_shell_in_foreground();
        if self.shell_fg_observed == Some(false) && fg {
            self.input_area_start = None;
        }
        self.shell_fg_observed = Some(fg);
        if fg && self.input_area_start.is_none() {
            self.input_area_start = Some(self.current_cursor_point());
        }
        fg
    }

    /// 判断 shell 输入行当前是否为空（用于内建命令 `/` 触发判定）。
    ///
    /// 原理：shell 会回显每一次行编辑，回显后光标总停在当前行内容的末尾，
    /// 因此“光标 == 输入区起点锚点” ⇔ 行内没有已输入的内容。锚点来源：
    /// - OSC 133;B（远程集成 shell，精确）；
    /// - 最近一次用户输入前捕获的回显锚点（本地 / 无集成 shell）。
    ///
    /// 程序在前台时始终返回 false（`/` 不应被拦截）。
    pub fn input_line_blank(&mut self) -> bool {
        let fg = self.observe_input_state();
        if !fg {
            return false;
        }
        match self.input_area_start {
            Some(anchor) => self.current_cursor_point() == anchor,
            // 理论不可达：observe_input_state 在 shell 前台时总会补上锚点。
            // 保守视为空行（与“新提示符”语义一致）。
            None => true,
        }
    }

    /// 显式终止底层进程/连接，避免终端实体被替换或关闭后造成资源泄漏。
    ///
    /// - 本地 PTY：向读线程发送 `Shutdown`，读线程退出并释放 `Pty`（回收 shell 子进程）。
    /// - russh 远程：发送 `InputMsg::Close`（连接任务仅在收到 Close 或发送端断开时退出；
    ///   仅 drop `RusshTerminal` 无法终止连接，因为 `state` 被任务自身持有）。
    /// - PTY 模式远程：显式 `close()` 发 `Shutdown`；只靠 drop 回调闭包会让
    ///   alacritty 事件循环在 channel 断开时 panic，且 ssh 子进程可能挂着。
    pub fn kill(&mut self) {
        // 挂接式终端：程序在守护进程里，本进程只是观看者。
        //
        // `kill` 的语义是"用户不要这个终端了"（关标签、关面板、换会话），
        // 所以要**通知守护进程结束程序**，而不是像本地终端那样关 PTY——
        // 那条路在这里根本不存在，PTY 不在本进程。
        //
        // 只在 `Drop` 里不这么做（见 `Drop` 的实现）：视图销毁 ≠ 用户要
        // 结束它，退出应用时所有视图都会销毁，那时杀程序就等于把
        // "关掉 deepterm 终端不死"这个功能整个抹掉。
        if let Some(address) = self.attached_address().map(str::to_owned) {
            log::info!("结束挂接式终端 {address}（用户关闭了它）");
            crate::daemon::session::close_terminal(&address);
            return;
        }
        // 本地终端：通知读线程退出，释放 PTY / 回收 shell 子进程。
        if let Some(sender) = &self.local_sender {
            sender.shutdown();
        }
        // PTY 模式 SSH：显式关闭事件循环与 ssh 子进程。
        if let Some(pty) = &self.ssh_pty_terminal {
            pty.close();
        }
        // russh 远程：显式关闭 SSH 连接
        if let Some(russh) = &self.russh_handle {
            russh.close();
        }
    }

    /// `scale` 是窗口所在显示的缩放（`Window::scale_factor()`）。它只影响
    /// 尺寸上报与 PTY 的 `ws_xpixel`，不影响网格行列数或布局——`bounds`
    /// 自身恒为逻辑点。
    pub fn resize(&mut self, bounds: TerminalBounds, scale: f32, cx: &mut Context<Self>) {
        let cols = bounds.num_columns();
        let rows = bounds.num_lines();

        // Guard against invalid resize dimensions
        if cols == 0 || rows == 0 {
            log::warn!("Skipping resize with invalid dimensions: {}x{}", cols, rows);
            return;
        }

        // 对应 ghostty `Surface.resize`：主线程立即更新像素几何（原点），
        // 网格与 PTY 走合并通道，渲染层在两次应用之间始终用「已应用」尺寸。
        self.terminal_bounds.bounds.origin = bounds.bounds.origin;

        // 必须在下面的早退之前更新：跨显示器拖动窗口时网格行列数可能一点
        // 没变、只有 DPI 变了，早退会把这个更新吞掉，读线程就会一直拿着旧
        // 几何上报（Retina ↔ 外接屏来回拖就会出现分辨率跳错）。
        let scale = normalize_scale(scale);
        let scale_changed = scale != self.display_scale;
        self.display_scale = scale;

        // 记下网格尺寸，供 `attach` 向守护进程报出真实大小。
        //
        // 恢复会话时拿不到 `window`（调用链一路把它丢了），只能靠这里
        // 在布局时留下的提示。见 `crate::terminal::grid_hint`。
        crate::terminal::grid_hint::remember(cols as u16, rows as u16);

        // 对应 ghostty `Terminal.resize` 的 cols/rows 未变早退。
        let applied_cols = self.terminal_bounds.num_columns();
        let applied_rows = self.terminal_bounds.num_lines();
        // **度量变化也要算变化。**
        //
        // 早退只看行列数会吞掉字体变更（用户改字号、换字体）后的新 cell
        // 尺寸：行列数可能恰好没变，但 `bounds` 里的 cell 宽高变了，而
        // `term_geometry`（`CSI 14/16 t` 上报、kitty 扫描器换算像素）与
        // PTY 的 `ws_xpixel` 都读它。吞掉之后 TUI 按旧像素尺寸算布局比例、
        // 图像缩放就会错，而本地渲染用的是每帧重算的度量，看不出异常。
        //
        // 挂接式终端还多一种来源：`new_attached` 用默认度量预置网格，首帧
        // 真实布局若行列数刚好相同，不比较度量就永远不会改正它。
        let metrics_changed = bounds.cell_width != self.terminal_bounds.cell_width
            || bounds.line_height != self.terminal_bounds.line_height;
        if cols == applied_cols && rows == applied_rows && !scale_changed && !metrics_changed {
            // 尺寸已与应用一致（可能拖回了旧尺寸）：撤销待应用的中间值。
            self.pending_resize = None;
            self.resize_task = None;
            return;
        }
        if cols == applied_cols && rows == applied_rows {
            // 只有 DPI / 字体度量变化：没有网格 reflow 可合并，但 PTY 与
            // 扫描器必须立刻拿到新几何，所以绕过 25ms 合并定时器直接应用。
            self.pending_resize = Some(bounds);
            self.apply_pending_resize(false, cx);
            return;
        }

        // 对应 ghostty `Surface.resize` → IO mailbox `.resize`（最新值覆盖）。
        self.pending_resize = Some(bounds);

        // deepterm 特有：PTY 以默认 55×18 启动，首帧需立即校正
        // （ghostty spawn 时就用 surface 实际尺寸创建 PTY，无此问题）。
        if !self.resize_primed {
            self.resize_primed = true;
            self.apply_pending_resize(false, cx);
            return;
        }

        // deepterm 特有：headless / 错误终端没有子进程可同步，立即应用以保持
        // 测试与基准确定性（ghostty 无此形态）。
        let has_local_sink = self.local_sender.is_some() || self.remote_resize_callback.is_some();
        if !has_local_sink {
            self.apply_pending_resize(false, cx);
            return;
        }

        // 1:1 对应 ghostty `termio/Thread.handleResize`：合并定时器活动期间
        // 只更新最新值、不重置定时器 —— 25ms 节流，持续拖动期间稳定 ~40Hz。
        if self.resize_task.is_some() {
            return;
        }
        self.resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_COALESCE_DELAY).await;
            let _ = this.update(cx, |terminal, cx| {
                terminal.resize_task = None;
                terminal.apply_pending_resize(true, cx);
            });
        }));
    }

    /// 1:1 对应 ghostty `Termio.resize`：pty、网格、渲染尺寸三者一次到位。
    ///
    /// 顺序与 ghostty 相反（先网格后 PTY），原因：ghostty 的 pty resize 与
    /// 网格 reflow 在同一线程顺序执行，子进程的重绘输出必然落在 reflow 之后；
    /// deepterm 的网格在主线程、输出解析在 IO 线程，若先发 SIGWINCH，子进程
    /// 的快速响应可能在网格 reflow 前被解析进旧网格。先 reflow 可保证新尺寸
    /// 的输出永远落在新网格上。
    fn apply_pending_resize(&mut self, wake: bool, cx: &mut Context<Self>) {
        self.resize_task = None;

        let Some(bounds) = self.pending_resize.take() else {
            return;
        };
        let cols = bounds.num_columns();
        let rows = bounds.num_lines();
        if cols == 0 || rows == 0 {
            return;
        }
        let applied_cols = self.terminal_bounds.num_columns();
        let applied_rows = self.terminal_bounds.num_lines();

        // 全量应用新 bounds（尺寸 + 度量 + 原点）—— 渲染层由此拿到新尺寸。
        self.terminal_bounds = bounds;
        let grid_changed = cols != applied_cols || rows != applied_rows;
        if grid_changed {
            {
                let mut term = self.term.lock();
                // 宽窗口会把“按行”的历史线性放大（250 列 × 10k 行 ≈ 60 MB）。
                // 必须在 reflow **之前**按新列数缩历史：否则 resize 会先把
                // 10k 行全部扩到 250 列，峰值仍然顶到 60 MB，缩完才降下来。
                // 只缩不涨，避免窗口变窄时重新申请几千行。
                let desired = scrollback_lines_for_cols(self.scrollback_requested, cols);
                if term.grid().history_size() > desired {
                    term.set_options(Self::terminal_config_with_scrollback(desired));
                }
                term.resize(alacritty_terminal::term::test::TermSize::new(cols, rows));
            }
            // 对应 ghostty `Terminal.resize` 尾部的 `flags.dirty.clear = true`：
            // resize 后强制渲染层全量重绘，行缓存不留任何旧尺寸的残留。
            self.input_area_start = None;
            // resize 后必须拿到与新几何一致的内容：`force_full_damage` 保证
            // 抢不到锁时会退回公平锁排队（而不是跳过本帧）。
            let _ = self.update_last_content(true);
        }

        // 注意：不能因 cols/rows 未变就跳过下面的通知。跨显示器拖动只改 DPI、
        // 不改网格，此时 PTY 的 `ws_xpixel` 与读线程扫描器的几何都必须刷新。
        //
        // 本地终端：通过读线程发送 resize 消息（cell 尺寸已按显示缩放换算成
        // 物理像素，读线程据此填扫描器几何并转给 PTY/ConPTY）。
        if let Some(ref sender) = self.local_sender {
            sender.resize(bounds.window_size(self.display_scale));
        }
        // 远程/挂接终端：通过回调通知对端调整窗口大小。
        //
        // 同时给出**物理像素**的 cell 尺寸（`bounds.window_size` 已按缩放
        // 换算）：挂接式终端的 PTY 在守护进程里，那一侧没有窗口、算不出
        // 单元格尺寸，`CSI 16 t` 与 `?2048` 只能靠这里送过去的值回答。
        if let Some(ref callback) = self.remote_resize_callback {
            let physical = bounds.window_size(self.display_scale);
            callback(
                cols as u16,
                rows as u16,
                physical.cell_width,
                physical.cell_height,
                self.display_scale,
            );
        }
        // 远程终端的字节在 UI 线程解析，没有读线程替扫描器维护几何，只能在这里
        // 推给它（本地路径由 LocalReader 负责）。
        self.sync_remote_scanner_geometry();

        // in-band size reports（`?2048`）在远程路径上由本层应答并**摘除**，
        // 序列进不到扫描器（见 `handle_probe_sequences`），所以扫描器的
        // `set_geometry` 重报不会发生——必须用本层自己的 `remote_mode_2048`
        // 补一次。ghostty `stream_terminal.zig` 的 `resize()` 同样是在模式
        // 启用期间每次尺寸变化都主动上报。
        if self.remote_protocol.mode_2048 {
            let report = crate::terminal::escape_scan::encode_size_report(
                crate::terminal::escape_scan::SizeReport::Mode2048,
                self.terminal_bounds.term_geometry(self.display_scale),
            );
            self.write_raw(report.as_bytes());
        }
        // 对应 ghostty `renderer_mailbox.push(.resize)` + `renderer_wakeup`。
        if wake {
            cx.emit(Event::Wakeup);
        }
    }

    /// 把当前几何告知远程扫描器。
    ///
    /// 尺寸上报（`CSI 16 t`/2048）由扫描器直接应答，删除类命令（`d=c` 等）
    /// 还要拿单元格尺寸把放置的像素尺寸换算成网格矩形——两者都需要几何。
    /// 本地路径在读线程里自己维护，远程路径没有读线程，只能在这里推。
    pub(super) fn sync_remote_scanner_geometry(&mut self) {
        let Some(scanner) = self.kitty_scanner.as_mut() else {
            return;
        };
        scanner.set_geometry(self.terminal_bounds.term_geometry(self.display_scale));
    }

    pub fn last_content(&self) -> &TerminalContent {
        &self.last_content
    }

    /// 每个可见行的内容指纹（与 `last_content().row_ranges` 等长）。
    pub fn row_hashes(&self) -> &[u64] {
        &self.last_content.row_hashes
    }

    /// 本帧相对上一帧的滚动位移；0 = 无整体滚动。
    pub fn scroll_shift(&self) -> isize {
        self.last_content.scroll_shift
    }

    /// 释放可重建的视口快照缓冲（隐藏标签用）。
    ///
    /// 只丢弃 `cells/row_ranges/row_hashes` 的堆容量，不碰网格；下一帧
    /// `content_dirty` 会走全量重建。
    pub fn release_snapshot_buffers(&mut self) {
        self.last_content.cells = Vec::new();
        self.last_content.row_ranges = Vec::new();
        self.last_content.row_hashes = Vec::new();
        self.last_content.scroll_shift = 0;
        self.content_dirty = true;
    }

    /// 收集视口里的 Unicode 占位符单元格（Kitty 图形协议 `U=1`）。
    ///
    /// 只挑 `U+10EEEE` 的单元格——绝大多数帧一个都没有，所以这里的成本就是
    /// 一遍字符比较。结果按 `(行, 列)` 升序：`last_content.cells` 本身就是按
    /// 可见行、行内列序排列的，顺序扫一遍即可。
    ///
    /// 为什么不直接让渲染层读 `last_content()`：那里需要同时持有终端实体的
    /// 借用和 kitty 存储锁，而两者都要参与 `plan_placeholders`。这里先拍平成
    /// 一份不借用终端的数据，渲染层拿去用就行。
    pub fn kitty_placeholder_cells(&self) -> Vec<crate::terminal::kitty::render::PlaceholderCell> {
        use crate::terminal::kitty::unicode::PLACEHOLDER;

        let mut out = Vec::new();
        for indexed in &self.last_content.cells {
            if indexed.cell.c != PLACEHOLDER {
                continue;
            }
            out.push(crate::terminal::kitty::render::PlaceholderCell {
                row: indexed.point.line.0,
                col: indexed.point.column.0 as u32,
                fg: indexed.cell.fg,
                underline_color: indexed.cell.underline_color,
                zerowidth: indexed.zerowidth,
            });
        }
        out
    }

    /// 取出 `viewport_row` 所在的软换行链（见 [`LinkChain`]）。
    ///
    /// 软换行在网格里是多行、在文本上是一个 token。长链接/长路径常被折断，
    /// 只看被点的那一行会把它腰斩成假链接（`https://exa` + `mple.com`，
    /// 或者后半截 `le.com/x` 被当成独立域名），所以识别必须按整条链拼起来
    /// 算，命中区再按行切开。
    ///
    /// **向前回溯是必须的**：续行的前半截在上一行，不回溯就等于拿残缺的一
    /// 半去做词法分析 —— 那正是「识别错误」的主要来源。链首贴着视口顶端
    /// 时，前半截还可能落在视口上方的 scrollback 里，能补则补；补不到就
    /// 保持「不认」，绝不「认错」。
    fn link_row_chain(&self, viewport_row: usize) -> LinkChain<'_> {
        let content = &self.last_content;
        if content.row_ranges.get(viewport_row).is_none() {
            return LinkChain {
                clicked_row: 0,
                rows: Vec::new(),
            };
        }
        // 向上回溯：上一行带 WRAPLINE ⟹ 它的内容是被点这行接续的。
        let mut first = viewport_row;
        while first > 0
            && viewport_row - first < MAX_LINK_CHAIN_ROWS
            && self.viewport_row_wrapped(first - 1)
        {
            first -= 1;
        }
        // 视口内的行已经占掉多少链预算，剩下的留给 scrollback 前缀。
        let prefix = if first == 0 {
            let budget = MAX_LINK_CHAIN_ROWS.saturating_sub(viewport_row - first + 1);
            self.scrollback_rows_above_viewport(budget)
        } else {
            Vec::new()
        };
        let prefix_len = prefix.len();
        let mut rows: Vec<Cow<'_, [IndexedCell]>> = prefix.into_iter().map(Cow::Owned).collect();
        let mut cursor = first;
        while let Some((start, end)) = content.row_ranges.get(cursor).copied() {
            rows.push(Cow::Borrowed(&content.cells[start..end]));
            // 只有「已越过被点的行」之后，链的终点才由 WRAPLINE 决定。
            if cursor >= viewport_row && !self.viewport_row_wrapped(cursor) {
                break;
            }
            if rows.len() >= MAX_LINK_CHAIN_ROWS || cursor + 1 >= content.row_ranges.len() {
                break;
            }
            cursor += 1;
        }
        LinkChain {
            clicked_row: prefix_len + (viewport_row - first),
            rows,
        }
    }

    /// 从视口上方最近的一行开始向上收集连续的 `WRAPLINE` 行（最多 `limit`
    /// 行），按文本顺序（旧→新）返回。
    ///
    /// 只有 hover 命中测试才走这里，而且只在链首贴着视口顶端（`first == 0`）
    /// 时；拿不到 `term` 锁就直接放弃 —— 宁可少认，也不能让鼠标移动被锁卡住。
    /// 到历史顶或遇到不带 `WRAPLINE` 的行即停：越界会读到压缩缓冲区的垃圾。
    fn scrollback_rows_above_viewport(&self, limit: usize) -> Vec<Vec<IndexedCell>> {
        if limit == 0 {
            return Vec::new();
        }
        let Some(term) = self.term.try_lock_unfair() else {
            return Vec::new();
        };
        let grid = term.grid();
        let display_offset = grid.display_offset();
        if display_offset == 0 {
            return Vec::new();
        }
        // 视口第 0 行是 `Line(-display_offset)`，它上面一行再减一。
        let mut line = Line(-(display_offset as i32) - 1);
        let oldest = Line(-(grid.history_size() as i32));
        let mut out: Vec<Vec<IndexedCell>> = Vec::new();
        while out.len() < limit && line >= oldest {
            let row = &grid[line];
            let wrapped = row.into_iter().any(|c| {
                c.flags
                    .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
            });
            if !wrapped {
                break;
            }
            let mut cells = Vec::with_capacity(row.len());
            for (col, cell) in row.into_iter().enumerate() {
                cells.push(IndexedCell {
                    point: AlacPoint::new(line, Column(col)),
                    cell: PackedCell::from(cell),
                    zerowidth: packed_zerowidth(cell),
                    hyperlink: cell.hyperlink(),
                });
            }
            out.push(cells);
            line -= 1;
        }
        out.reverse();
        out
    }

    /// 命中测试：被点 viewport 位置在软换行链上的三种链接候选。
    ///
    /// 按需从 `last_content.cells` 现算（不缓存）：hover 是唯一消费方，
    /// 每帧为没人看的行做扫描纯属浪费，而缓存又会因为「重建时快照已过期」
    /// 而认错链接。三种识别共用同一条链；消费方（`TerminalView`）负责按
    /// `(行, 列, 内容代次, …)` 记住上一格的结果。
    ///
    /// 识别范围是被点行所在的整条软换行链（前后都算），但每种命中都只返回
    /// 被点那一行上的区间：hover 高亮不该跑到相邻行去。
    pub fn link_hits_at_viewport_position(&self, viewport_row: usize, col: usize) -> LinkHits {
        use crate::terminal::file_link_detector::{detect_files_in_rows, file_hit_at_col};
        let chain = self.link_row_chain(viewport_row);
        if chain.rows.is_empty() {
            return LinkHits::default();
        }
        let fits = |row: usize, start_col: usize, end_col: usize| {
            row == chain.clicked_row && col >= start_col && col < end_col
        };
        let hyperlink =
            crate::terminal::link_detector::detect_hyperlinks_in_rows(chain.row_slices())
                .into_iter()
                .find(|(row, range)| fits(*row, range.start_col, range.end_col))
                .map(|(_, range)| (range.uri, range.id, range.start_col, range.end_col));
        let url = crate::terminal::link_detector::detect_urls_in_rows(chain.row_slices())
            .into_iter()
            .find(|(row, range)| fits(*row, range.start_col, range.end_col))
            .map(|(_, range)| (range.url.into(), range.start_col, range.end_col));
        let file = {
            let hits = detect_files_in_rows(chain.row_slices());
            file_hit_at_col(&hits, chain.clicked_row, col).cloned()
        };
        LinkHits {
            hyperlink,
            url,
            file,
        }
    }

    /// Whether the viewport row is soft-wrapped onto the next row.
    pub fn viewport_row_wrapped(&self, viewport_row: usize) -> bool {
        let content = &self.last_content;
        let Some((start, end)) = content.row_ranges.get(viewport_row).copied() else {
            return false;
        };
        if start >= end {
            return false;
        }
        content.cells[start..end].iter().any(|c| {
            c.cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
        })
    }
}
