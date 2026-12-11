// Module — 视图：团队留言板（交付确认 / 留言板 / 进度记录）
(function() {
  const U = () => window.ModuleApp?.Utils;
  const escapeHtml = (s) => {
    const u = U();
    return u
      ? u.escapeHtml(s)
      : String(s ?? '')
          .replace(/&/g, '&amp;')
          .replace(/</g, '&lt;')
          .replace(/>/g, '&gt;')
          .replace(/"/g, '&quot;')
          .replace(/'/g, '&#39;');
  };

  function fmtTime(iso) {
    if (!iso) return '';
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return String(iso);
    const pad = (n) => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }

  async function fetchCurrentWorkspace() {
    try {
      const res = await fetch('/api/workspaces');
      if (!res.ok) return null;
      const data = await res.json();
      const list = Array.isArray(data?.workspaces) ? data.workspaces : [];
      if (list.length === 0) return null;
      let currentId = '';
      try { currentId = localStorage.getItem('mwWorkspaceId') || ''; } catch {}
      return list.find(w => w.id === currentId) || list[0];
    } catch {
      return null;
    }
  }

  function buildMembersMap(ws) {
    const map = new Map();
    if (ws && Array.isArray(ws.members)) {
      ws.members.forEach(m => {
        if (m && m.userId) map.set(m.userId, m.username || m.userId);
      });
    }
    return map;
  }

  function authorName(membersMap, authorId) {
    if (!authorId) return '未知';
    if (membersMap.has(authorId)) return membersMap.get(authorId);
    return String(authorId).slice(0, 8);
  }

  async function triggerAppRefresh(state) {
    if (typeof window.ModuleApp?.reload === 'function') {
      await window.ModuleApp.reload();
      return;
    }
    if (typeof window.ModuleApp?.refresh === 'function') {
      await window.ModuleApp.refresh();
      return;
    }
    if (typeof window.loadTasks === 'function') {
      await window.loadTasks();
      return;
    }
    try {
      if (window.api?.tasks?.getAll && BoardView._container) {
        const tasks = await window.api.tasks.getAll();
        const nextState = Object.assign({}, state || {}, { tasks: Array.isArray(tasks) ? tasks : [] });
        await BoardView.render(nextState);
        return;
      }
    } catch {}
    location.reload();
  }

  const BoardView = {
    _container: null,
    _renderVersion: 0,
    _showTrash: false,
    _replyToId: null,
    _selectedTaskId: '',
    _lastState: null,

    mount(container) {
      this._container = container;
    },

    unmount() {
      this._renderVersion++; // gbfix 缺陷 2：作废在途渲染
      this._container = null;
      this._replyToId = null;
    },

    // gbfix 缺陷 2(b)：离开本视图时由 CoreServices.switchView 调用，
    // 只 bump 令牌、不碰 _container（与 ReportsView.cancelRender 同模式）。
    cancelRender() {
      this._renderVersion++;
    },

    async render(state) {
      if (!this._container) return;
      // gbfix 缺陷 2(a)：渲染失效令牌 + 当前视图名守卫。每次 render
      // 领一个新令牌；每次 innerHTML 写之前校验令牌仍是最新且当前
      // 视图仍是 board，否则静默丢弃——防止在途的旧渲染覆盖用户
      // 已切到的新视图（与 GanttView._renderId 同模式）。
      const version = ++this._renderVersion;
      const isStale = () => version !== this._renderVersion || !this._container
        || (window.ModuleApp?.State?.state?.view && window.ModuleApp.State.state.view !== 'board');
      this._lastState = state || { tasks: [] };
      const allTasks = Array.isArray(this._lastState.tasks) ? this._lastState.tasks : [];

      const ws = await fetchCurrentWorkspace();
      // dbg14 #4: a failed workspace load must not fall through to
      // team endpoints (it used to render as if personal-mode did
      // not apply, with an empty member map). Show an error + retry.
      // gbfix 缺陷 2(a)：写屏前先过失效守卫（旧的 dbg14 #5 只判
      // _container 是否被置空，本视图从不 unmount，所以永不触发）。
      if (isStale()) return;
      if (!ws) {
        this._container.innerHTML = `
          <div class="empty-state">
            <div class="empty-state-title">工作区加载失败</div>
            <div class="empty-state-hint">请检查网络后重试。</div>
            <div style="margin-top:12px;"><button class="btn btn-primary" data-action="retry-load">重试</button></div>
          </div>`;
        this._bindEvents();
        return;
      }
      // dbg14 #1: view-level read-only guard (defense in depth — the
      // shell CSS + banner already hide write controls on the normal
      // path; this covers a stale body.ws-archived class).
      const isArchived = Boolean(ws.archivedAt);
      if (ws.mode === 'personal') {
        if (isStale()) return;
        this._container.innerHTML = `
          <div class="empty-state">
            <div class="empty-state-title">个人工作区暂不启用团队留言板</div>
            <div class="empty-state-hint">请切换到团队或项目工作区后查看交付确认、留言板与进度记录。</div>
          </div>`;
        return;
      }

      const membersMap = buildMembersMap(ws);
      const deliveredTasks = allTasks.filter(t => t && t.status === 'delivered' && !t.completed);
      const activeTasks = allTasks.filter(t => t && !t.completed);
      if (!this._selectedTaskId || !activeTasks.some(t => t.id === this._selectedTaskId)) {
        this._selectedTaskId = activeTasks[0]?.id || '';
      }

      let messages = [];
      let messagesErr = '';
      try {
        const res = await window.api.board.list(this._showTrash);
        messages = Array.isArray(res) ? res : (Array.isArray(res?.messages) ? res.messages : []);
      } catch (e) {
        messagesErr = e?.message || '加载留言失败';
      }

      let progressEntries = [];
      let progressErr = '';
      if (this._selectedTaskId) {
        try {
          const res = await window.api.progress.list(this._selectedTaskId);
          progressEntries = Array.isArray(res) ? res : (Array.isArray(res?.entries) ? res.entries : []);
        } catch (e) {
          progressErr = e?.message || '加载进度失败';
        }
      }

      let proposals = [];
      let proposalsErr = '';
      try {
        const res = await window.api.proposals.list();
        proposals = Array.isArray(res) ? res : [];
      } catch (e) {
        proposalsErr = e?.message || '加载提案失败';
      }
      let reviews = [];
      let reviewsErr = '';
      try {
        const res = await window.api.reviews.list();
        reviews = Array.isArray(res) ? res : [];
      } catch (e) {
        reviewsErr = e?.message || '加载复盘失败';
      }

      const section1Html = this._renderDeliverySection(deliveredTasks, isArchived);
      const section2Html = this._renderBoardSection(messages, messagesErr, membersMap, isArchived);
      const section3Html = this._renderProgressSection(activeTasks, progressEntries, progressErr, membersMap, isArchived);
      const section4Html = this._renderProposalsSection(proposals, proposalsErr, isArchived);
      const section5Html = this._renderReviewsSection(reviews, membersMap, reviewsErr, isArchived);

      // dbg14 #5: the view may have been unmounted during the awaits.
      // gbfix 缺陷 2(a)：改为令牌 + 视图名守卫（见 render 头）。
      if (isStale()) return;
      this._container.innerHTML = `
        <div class="task-tree" style="display:flex;flex-direction:column;gap:20px;">
          ${isArchived ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 12px;border:1px solid var(--border,rgba(128,128,128,.25));border-radius:6px;">该工作区已归档，只读 — 写入功能已禁用</div>` : ''}
          ${section1Html}
          ${section2Html}
          ${section3Html}
          ${section4Html}
          ${section5Html}
        </div>`;

      this._bindEvents();
    },

    _renderDeliverySection(deliveredTasks, isArchived) {
      const itemsHtml = deliveredTasks.length === 0
        ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">暂无待确认交付的任务</div>`
        : deliveredTasks.map(t => `
          <div class="task-row" data-delivery-id="${escapeHtml(t.id)}" style="display:flex;align-items:center;justify-content:space-between;gap:12px;padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">
            <span style="flex:1;">${escapeHtml(t.content)}</span>
            ${isArchived ? '' : `<span style="display:flex;gap:8px;flex-shrink:0;">
              <button class="btn btn-primary" data-action="confirm-delivery" data-id="${escapeHtml(t.id)}">确认完成</button>
              <button class="btn btn-ghost" data-action="return-delivery" data-id="${escapeHtml(t.id)}">退回</button>
            </span>`}
          </div>`).join('');

      return `
        <section>
          <h3 style="margin:0 0 10px;font-size:15px;">待确认交付</h3>
          ${itemsHtml}
        </section>`;
    },

    _renderBoardSection(messages, messagesErr, membersMap, isArchived) {
      const trashLabel = this._showTrash ? '返回留言板' : '回收站';
      let listHtml = '';
      if (messagesErr) {
        listHtml = `<div style="color:var(--danger,#dc2626);font-size:13px;">${escapeHtml(messagesErr)}</div>`;
      } else if (this._showTrash) {
        const deleted = messages.filter(m => m && m.deletedAt);
        listHtml = deleted.length === 0
          ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">回收站为空</div>`
          : deleted.map(m => `
            <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));display:flex;justify-content:space-between;gap:12px;">
              <div style="flex:1;">
                <div style="font-size:12px;color:var(--fg-soft);">${escapeHtml(authorName(membersMap, m.authorId))} · ${escapeHtml(fmtTime(m.createdAt))}</div>
                <div style="margin-top:4px;white-space:pre-wrap;">${escapeHtml(m.body)}</div>
              </div>
              ${isArchived ? '' : `<button class="btn btn-ghost" data-action="restore-msg" data-id="${escapeHtml(m.id)}">恢复</button>`}
            </div>`).join('');
      } else {
        const active = messages.filter(m => m && !m.deletedAt);
        const topLevel = active.filter(m => !m.parentId);
        const repliesByParent = new Map();
        active.filter(m => m.parentId).forEach(r => {
          if (!repliesByParent.has(r.parentId)) repliesByParent.set(r.parentId, []);
          repliesByParent.get(r.parentId).push(r);
        });

        listHtml = topLevel.length === 0
          ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">暂无留言</div>`
          : topLevel.map(m => {
            const replies = repliesByParent.get(m.id) || [];
            const repliesHtml = replies.map(r => `
              <div style="margin:8px 0 0 20px;padding-left:10px;border-left:2px solid var(--border,rgba(128,128,128,.25));display:flex;justify-content:space-between;gap:10px;">
                <div style="flex:1;">
                  <div style="font-size:12px;color:var(--fg-soft);">${escapeHtml(authorName(membersMap, r.authorId))} · ${escapeHtml(fmtTime(r.createdAt))}</div>
                  <div style="margin-top:2px;white-space:pre-wrap;">${escapeHtml(r.body)}</div>
                </div>
                ${isArchived ? '' : `<button class="btn btn-ghost" data-action="delete-msg" data-id="${escapeHtml(r.id)}">删除</button>`}
              </div>`).join('');

            const replyBoxHtml = (!isArchived && this._replyToId === m.id) ? `
              <div class="board-reply-form" style="margin:8px 0 0 20px;display:flex;flex-direction:column;gap:6px;">
                <textarea id="boardReplyInput" rows="2" placeholder="输入回复内容..." style="width:100%;padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);"></textarea>
                <div style="display:flex;gap:8px;">
                  <button class="btn btn-primary" data-action="submit-reply" data-id="${escapeHtml(m.id)}">发送</button>
                  <button class="btn btn-ghost" data-action="cancel-reply">取消</button>
                </div>
              </div>` : '';

            return `
              <div style="padding:10px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">
                <div style="display:flex;justify-content:space-between;gap:12px;">
                  <div style="flex:1;">
                    <div style="font-size:12px;color:var(--fg-soft);">${escapeHtml(authorName(membersMap, m.authorId))} · ${escapeHtml(fmtTime(m.createdAt))}</div>
                    <div style="margin-top:4px;white-space:pre-wrap;">${escapeHtml(m.body)}</div>
                  </div>
                  ${isArchived ? '' : `<span style="display:flex;gap:6px;flex-shrink:0;align-items:flex-start;">
                    <button class="btn btn-ghost" data-action="reply-msg" data-id="${escapeHtml(m.id)}">回复</button>
                    <button class="btn btn-ghost" data-action="delete-msg" data-id="${escapeHtml(m.id)}">删除</button>
                  </span>`}
                </div>
                ${repliesHtml}
                ${replyBoxHtml}
              </div>`;
          }).join('');
      }

      const postBoxHtml = (this._showTrash || isArchived) ? '' : `
        <div class="board-post-form" style="margin-bottom:12px;display:flex;flex-direction:column;gap:8px;">
          <textarea id="boardPostInput" rows="2" placeholder="发布团队留言..." style="width:100%;padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);"></textarea>
          <div><button class="btn btn-primary" data-action="post-msg">发布</button></div>
        </div>`;

      return `
        <section>
          <div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:10px;">
            <h3 style="margin:0;font-size:15px;">留言板</h3>
            <button class="btn btn-ghost" data-action="toggle-trash">${trashLabel}</button>
          </div>
          ${postBoxHtml}
          ${listHtml}
        </section>`;
    },

    _renderProgressSection(activeTasks, progressEntries, progressErr, membersMap, isArchived) {
      const optionsHtml = activeTasks.map(t =>
        `<option value="${escapeHtml(t.id)}"${t.id === this._selectedTaskId ? ' selected' : ''}>${escapeHtml(t.content)}</option>`
      ).join('');

      let entriesHtml = '';
      if (activeTasks.length === 0) {
        entriesHtml = `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">暂无进行中的任务</div>`;
      } else if (progressErr) {
        entriesHtml = `<div style="color:var(--danger,#dc2626);font-size:13px;">${escapeHtml(progressErr)}</div>`;
      } else if (progressEntries.length === 0) {
        entriesHtml = `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">该任务暂无进度记录</div>`;
      } else {
        entriesHtml = progressEntries.map(p => `
          <div style="padding:6px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">
            <div style="font-size:12px;color:var(--fg-soft);">${escapeHtml(authorName(membersMap, p.authorId))} · ${escapeHtml(fmtTime(p.createdAt))}</div>
            <div style="margin-top:2px;white-space:pre-wrap;">${escapeHtml(p.body)}</div>
          </div>`).join('');
      }

      const appendHtml = (activeTasks.length === 0 || isArchived) ? '' : `
        <div class="progress-append-form" style="margin-top:10px;display:flex;flex-direction:column;gap:8px;">
          <textarea id="progressInput" rows="2" placeholder="追加任务进度..." style="width:100%;padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);"></textarea>
          <div><button class="btn btn-primary" data-action="append-progress">追加</button></div>
        </div>`;

      return `
        <section>
          <div style="display:flex;align-items:center;justify-content:space-between;gap:12px;margin-bottom:10px;">
            <h3 style="margin:0;font-size:15px;">进度记录</h3>
            <select id="progressTaskSelect" class="project-scope-select">${optionsHtml}</select>
          </div>
          ${entriesHtml}
          ${appendHtml}
        </section>`;
    },


    _renderProposalsSection(proposals, proposalsErr, isArchived) {
      const pending = proposals.filter(p => p && p.status === 'pending');
      const itemsHtml = proposalsErr
        ? `<div style="color:var(--danger,#dc2626);font-size:13px;">${escapeHtml(proposalsErr)}</div>`
        : pending.length === 0
        ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">暂无待确认提案</div>`
        : pending.map(p => `
          <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">
            <div style="display:flex;justify-content:space-between;gap:12px;">
              <span style="flex:1;"><b>${escapeHtml(p.title)}</b> <span style="color:var(--fg-soft);font-size:12px;">${p.kind === 'nl_tasks' ? '自然语言' : 'MCP'} · 过期 ${escapeHtml(fmtTime(p.expiresAt))}</span></span>
              ${isArchived ? '' : `<span style="display:flex;gap:8px;flex-shrink:0;">
                <button class="btn btn-primary" data-action="confirm-proposal" data-id="${escapeHtml(p.id)}">确认落地</button>
                <button class="btn btn-ghost" data-action="reject-proposal" data-id="${escapeHtml(p.id)}">拒绝</button>
              </span>`}
            </div>
            <div style="font-size:12px;color:var(--fg-soft);margin-top:4px;white-space:pre-wrap;">${(p.summary || []).map(escapeHtml).join('\n')}</div>
          </div>`).join('');
      return `
        <section>
          <h3 style="margin:0 0 10px;font-size:15px;">待确认提案</h3>
          ${isArchived ? '' : `<div class="nl-propose-form" style="display:flex;flex-direction:column;gap:8px;margin-bottom:8px;">
            <textarea id="nlInput" rows="2" placeholder="自然语言建任务（需先配置 AI）：输入需求，AI 生成草案进提案，确认后才落地..." style="width:100%;padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);"></textarea>
            <div><button class="btn btn-primary" data-action="nl-propose">生成提案</button></div>
          </div>`}
          ${itemsHtml}
        </section>`;
    },

    _renderReviewsSection(reviews, membersMap, reviewsErr, isArchived) {
      const itemsHtml = reviewsErr
        ? `<div style="color:var(--danger,#dc2626);font-size:13px;">${escapeHtml(reviewsErr)}</div>`
        : reviews.length === 0
        ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 0;">暂无复盘</div>`
        : reviews.slice(0, 6).map(r => {
            const led = r.ledger || {};
            const status = r.confirmedBy ? '已发布' : (r.aiDraft ? 'AI 草稿待确认' : '流水账待确认');
            return `
          <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">
            <div style="display:flex;justify-content:space-between;gap:12px;">
              <span style="flex:1;"><b>${escapeHtml(r.periodKind)} ${escapeHtml(r.periodId)}</b> <span style="color:var(--fg-soft);font-size:12px;">${status} · 完成 ${(led.completed || []).length} · 待确认交付 ${(led.deliveredPending || []).length} · 逾期 ${(led.overdue || []).length}</span></span>
              ${isArchived ? '' : `<span style="display:flex;gap:8px;flex-shrink:0;">
                ${r.aiDraft ? '' : `<button class="btn btn-ghost" data-action="review-draft" data-id="${escapeHtml(r.id)}">AI 草稿</button>`}
                ${r.confirmedBy ? '' : `<button class="btn btn-primary" data-action="review-confirm" data-id="${escapeHtml(r.id)}">确认发布</button>`}
              </span>`}
            </div>
            ${r.aiDraft ? `<div style="font-size:13px;margin-top:6px;white-space:pre-wrap;">${escapeHtml(r.aiDraft)}</div>` : ''}
          </div>`;
          }).join('');
      return `
        <section>
          <div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:10px;">
            <h3 style="margin:0;font-size:15px;">项目复盘</h3>
            ${isArchived ? '' : `<span style="display:flex;gap:8px;">
              <button class="btn btn-ghost" data-action="review-gen" data-kind="week">生成周复盘</button>
              <button class="btn btn-ghost" data-action="review-gen" data-kind="month">月复盘</button>
              <button class="btn btn-ghost" data-action="review-gen" data-kind="quarter">季复盘</button>
            </span>`}
          </div>
          ${itemsHtml}
        </section>`;
    },

    _bindEvents() {
      const root = this._container;
      if (!root) return;

      const taskSel = root.querySelector('#progressTaskSelect');
      if (taskSel) {
        taskSel.addEventListener('change', () => {
          this._selectedTaskId = taskSel.value;
          this.render(this._lastState);
        });
      }

      root.querySelectorAll('[data-action]').forEach(btn => {
        btn.addEventListener('click', async () => {
          const action = btn.dataset.action;
          const id = btn.dataset.id;
          try {
            if (action === 'retry-load') {
              await this.render(this._lastState);
            } else if (action === 'confirm-delivery' && id) {
              await window.api.delivery.confirm(id);
              await triggerAppRefresh(this._lastState);
            } else if (action === 'return-delivery' && id) {
              const reason = window.prompt('请输入退回原因：');
              if (reason === null) return;
              await window.api.delivery.returnBack(id, reason.trim());
              await triggerAppRefresh(this._lastState);
            } else if (action === 'toggle-trash') {
              this._showTrash = !this._showTrash;
              this._replyToId = null;
              await this.render(this._lastState);
            } else if (action === 'post-msg') {
              const ta = root.querySelector('#boardPostInput');
              const body = ta ? ta.value.trim() : '';
              if (!body) return;
              await window.api.board.post(body);
              await this.render(this._lastState);
            } else if (action === 'reply-msg' && id) {
              this._replyToId = this._replyToId === id ? null : id;
              await this.render(this._lastState);
            } else if (action === 'cancel-reply') {
              this._replyToId = null;
              await this.render(this._lastState);
            } else if (action === 'submit-reply' && id) {
              const ta = root.querySelector('#boardReplyInput');
              const body = ta ? ta.value.trim() : '';
              if (!body) return;
              await window.api.board.post(body, id);
              this._replyToId = null;
              await this.render(this._lastState);
            } else if (action === 'delete-msg' && id) {
              // 1209d：此前留言删除无任何确认，一点即删。改为专属确认：
              // 软删除、进回收站可恢复（与任务/备忘的 Ctrl+Z 口径区分开）。
              // Modal 缺失时 confirmed 为 undefined，不阻塞旧行为。
              const isEn = window.ModuleApp?.I18n?.getLocale?.() === 'en-US';
              const confirmed = await window.ModuleApp?.Modal?.confirm?.({
                title: isEn ? 'Delete Message' : '删除留言',
                message: isEn ? 'Delete this message? It will move to the trash and can be restored there.' : '确定删除这条留言吗？删除后会进入回收站，可在回收站恢复。',
                okText: isEn ? 'Delete' : '删除',
                danger: true,
              });
              if (confirmed === false) return;
              await window.api.board.remove(id);
              await this.render(this._lastState);
            } else if (action === 'restore-msg' && id) {
              await window.api.board.restore(id);
              await this.render(this._lastState);
            } else if (action === 'nl-propose') {
              const ta = root.querySelector('#nlInput');
              const text = ta ? ta.value.trim() : '';
              if (!text) return;
              await window.api.proposals.proposeFromText(text);
              await this.render(this._lastState);
            } else if (action === 'confirm-proposal' && id) {
              await window.api.proposals.confirm(id);
              await triggerAppRefresh(this._lastState);
            } else if (action === 'reject-proposal' && id) {
              await window.api.proposals.reject(id);
              await this.render(this._lastState);
            } else if (action === 'review-gen') {
              await window.api.reviews.generate(btn.dataset.kind);
              await this.render(this._lastState);
            } else if (action === 'review-draft' && id) {
              await window.api.reviews.setDraft(id);
              await this.render(this._lastState);
            } else if (action === 'review-confirm' && id) {
              await window.api.reviews.confirm(id);
              await this.render(this._lastState);
            } else if (action === 'append-progress') {
              const ta = root.querySelector('#progressInput');
              const body = ta ? ta.value.trim() : '';
              if (!body || !this._selectedTaskId) return;
              await window.api.progress.append(this._selectedTaskId, body);
              await this.render(this._lastState);
            }
          } catch (err) {
            const msg = (window.ModuleApp.friendlyGateError ? window.ModuleApp.friendlyGateError(err) : err?.message) || '操作失败';
            if (window.ModuleApp.Toast?.show) window.ModuleApp.Toast.show(msg, 'error');
            else window.alert(msg);
          }
        });
      });
    },
  };

  window.ModuleApp = window.ModuleApp || {};
  window.ModuleApp.BoardView = BoardView;
})();
