// Module — 视图：派发 / 通知收件箱 / 跨工作区合并（Wave-2）
(function() {
  const escapeHtml = (s) => String(s ?? '')
    .replace(/&/g, '&amp;').replace(/</g, '&lt;')
    .replace(/>/g, '&gt;').replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');

  // grokbot 1209c：派发视图的错误提示改走与其它视图一致的 Toast，
  // 不再用原生 alert（Toast 未加载时才回退 alert，防静默吞错）。
  function showDispatchError(msg) {
    if (window.ModuleApp.Toast?.show) window.ModuleApp.Toast.show(msg, 'error');
    else window.alert(msg);
  }

  function fmtTime(iso) {
    if (!iso) return '';
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return String(iso);
    const pad = (n) => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }

  // dbg14 #3: a failed load must be visible, not silently []. The
  // old [] made DispatchView fall through to the "switch workspace"
  // empty state (and a failed myUserId made 'me' '' so the member
  // filter wrongly listed the current user as a dispatch target).
  async function fetchWorkspaces() {
    const res = await fetch('/api/workspaces');
    if (!res.ok) throw new Error('加载工作区失败（HTTP ' + res.status + '）');
    const data = await res.json();
    return Array.isArray(data?.workspaces) ? data.workspaces : [];
  }

  function currentWorkspace(list) {
    let currentId = '';
    try { currentId = localStorage.getItem('mwWorkspaceId') || ''; } catch {}
    return list.find(w => w.id === currentId) || list[0] || null;
  }

  async function myUserId() {
    const r = await fetch('/api/auth_status');
    if (!r.ok) throw new Error('加载当前用户失败（HTTP ' + r.status + '）');
    const d = await r.json();
    if (!d.userId) throw new Error('加载当前用户失败');
    return d.userId;
  }

  // gbfix 缺陷 2(a)：渲染失效守卫（与 BoardView 同模式）。renderFn
  // 在开头领令牌（++self._renderVersion）；每次 innerHTML 写之前
  // 校验令牌仍是最新、容器仍在、当前视图仍是本视图，否则静默丢弃，
  // 防止在途的旧渲染覆盖用户已切到的新视图。
  function isViewStale(self, version) {
    return version !== self._renderVersion || !self._container
      || (window.ModuleApp?.State?.state?.view && window.ModuleApp.State.state.view !== self._viewName);
  }

  function baseView(viewName, renderFn) {
    return {
      _container: null,
      _viewName: viewName,
      _renderVersion: 0,
      mount(c) { this._container = c; },
      unmount() { this._renderVersion++; this._container = null; },
      // gbfix 缺陷 2(b)：离开本视图时由 CoreServices.switchView 调用，
      // 只 bump 令牌、不碰 _container（与 ReportsView.cancelRender 同模式）。
      cancelRender() { this._renderVersion++; },
      render(state) {
        // Grok debug #4-1: 外层 catch 必须认代际。旧渲染 A 离开后
        // 又重入同视图时，视图名判断挡不住 A 的迟到 reject 写进
        // B 的占位符（甚至盖掉 B 的错误页留下过期错误）。
        const seq = (this._renderSeq = (this._renderSeq || 0) + 1);
        return renderFn(this, state).catch((e) => {
          if (seq !== this._renderSeq) return;
          // grokbot 1209 复审补漏：renderFn 的预期失败都已各自写屏，
          // 这里只兜未预料的异常——且仅当容器还停在 switchView 放的
          // 加载占位（或为空）时才写错误落点，绝不覆盖已渲染内容。
          const c = this._container;
          if (!c) return;
          if (window.ModuleApp?.State?.state?.view !== this._viewName) return;
          if (c.children.length && !c.querySelector('.app-loading')) return;
          c.innerHTML = `<div class="empty-state"><div class="empty-state-title">加载失败</div><div class="empty-state-hint">${escapeHtml(e?.message || '加载失败')}</div><div style="margin-top:12px;"><button class="btn btn-primary" data-bview-retry>重试</button></div></div>`;
          c.querySelector('[data-bview-retry]')?.addEventListener('click', () => this.render(state));
        });
      },
    };
  }

  const STATUS_LABEL = {
    inbox: '待领取', accepted: '已领取', rejected: '已拒收',
    delivered: '已交付', confirmed: '已确认', returned: '已退回',
  };

  // ---------------- 派发视图 ----------------
  const DispatchView = baseView('dispatch', async (self) => {
    if (!self._container) return;
    const version = ++self._renderVersion;
    // dbg14 #3: workspace / user load failure is an explicit error
    // state with retry — never the misleading "switch workspace"
    // empty state, and never a '' me that breaks the member filter.
    let list, ws, me;
    try {
      list = await fetchWorkspaces();
      ws = currentWorkspace(list);
      me = await myUserId();
    } catch (e) {
      if (isViewStale(self, version)) return;
      self._container.innerHTML = `<div class="empty-state"><div class="empty-state-title">派发视图加载失败</div><div class="empty-state-hint">${escapeHtml(e?.message || '加载失败')}</div><div style="margin-top:12px;"><button class="btn btn-primary" data-daction="retry-load">重试</button></div></div>`;
      self._container.querySelector('[data-daction="retry-load"]')?.addEventListener('click', () => DispatchView.render({}));
      return;
    }
    if (!ws || ws.mode === 'personal') {
      if (isViewStale(self, version)) return;
      self._container.innerHTML = `<div class="empty-state"><div class="empty-state-title">派发在项目工作区中使用</div><div class="empty-state-hint">请切换到项目（派发）工作区后查看收件箱与派发看板。</div><div style="margin-top:12px;"><a class="btn btn-primary" href="workspaces.html">去切换工作区</a></div></div>`;
      return;
    }
    // dbg14 #1: archived workspace is read-only — write actions are
    // omitted, the read-only workview stays (defense in depth; the
    // shell CSS + banner already hide these on the normal path).
    const isArchived = Boolean(ws.archivedAt);
    const members = Array.isArray(ws.members) ? ws.members : [];
    const nameOf = (id) => (members.find(m => m.userId === id) || {}).username || String(id || '').slice(0, 8);
    const isManager = ['pm', 'owner', 'admin'].includes(ws.role);
    let dispatches = [];
    let err = '';
    try {
      const res = await window.api.dispatch.list();
      dispatches = Array.isArray(res) ? res : [];
    } catch (e) { err = e?.message || '加载派发失败'; }

    const mine = dispatches.filter(d => d.assigneeId === me);
    const managed = isManager ? dispatches : [];
    const row = (d, actions) => `
      <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));display:flex;justify-content:space-between;gap:12px;">
        <div style="flex:1;">
          <div><b>${escapeHtml(d.title)}</b> <span style="color:var(--fg-soft);font-size:12px;">${escapeHtml(STATUS_LABEL[d.status] || d.status)}${d.deadline ? ' · 截止 ' + escapeHtml(d.deadline) : ''}</span></div>
          <div style="font-size:12px;color:var(--fg-soft);">派发人 ${escapeHtml(nameOf(d.createdBy))} · 接收人 ${escapeHtml(nameOf(d.assigneeId))}${d.suggestedParentPath?.length ? ' · 建议位置 ' + escapeHtml(d.suggestedParentPath.join(' / ')) : ''}${d.reschedule?.status === 'pending' ? ' · 改期申请待批（' + escapeHtml(d.reschedule.requestedDeadline) + '）' : ''}${d.rejectReason ? ' · 理由：' + escapeHtml(d.rejectReason) : ''}</div>
        </div>
        <span style="display:flex;gap:6px;flex-shrink:0;align-items:flex-start;">${actions}</span>
      </div>`;

    const mineHtml = mine.length === 0
      ? `<div style="color:var(--fg-soft);font-size:13px;">暂无派发给我的任务</div>`
      : mine.map(d => {
          let actions = '';
          if (isArchived) {
            actions = '';
          } else if (d.status === 'inbox') actions = `<button class="btn btn-primary" data-daction="accept" data-id="${escapeHtml(d.id)}">领取</button><button class="btn btn-ghost" data-daction="reject" data-id="${escapeHtml(d.id)}">拒收</button>`;
          else if (d.status === 'accepted') actions = `<button class="btn btn-primary" data-daction="deliver" data-id="${escapeHtml(d.id)}">交付</button><button class="btn btn-ghost" data-daction="reschedule" data-id="${escapeHtml(d.id)}">申请改期</button>`;
          // returned 必须先重新领取（后端 deliver 只接受 accepted，
          // probe_final 已钉死该状态机）；旧 UI 给「交付」是死路，
          // 点了必报 Cannot deliver...returned 且无领取入口。
          else if (d.status === 'returned') actions = `<button class="btn btn-primary" data-daction="accept" data-id="${escapeHtml(d.id)}">重新领取</button><button class="btn btn-ghost" data-daction="reschedule" data-id="${escapeHtml(d.id)}">申请改期</button>`;
          return row(d, actions);
        }).join('');

    const managedHtml = managed.length === 0
      ? `<div style="color:var(--fg-soft);font-size:13px;">暂无派发记录</div>`
      : managed.map(d => {
          let actions = '';
          if (!isArchived) {
            if (d.status === 'delivered') actions = `<button class="btn btn-primary" data-daction="confirm" data-id="${escapeHtml(d.id)}">确认</button><button class="btn btn-ghost" data-daction="return" data-id="${escapeHtml(d.id)}">退回</button>`;
            // 改期只能在规划阶段（inbox/accepted/returned）裁定，
            // 与后端 decide_reschedule 的状态集合一致。
            if (d.reschedule?.status === 'pending' && ['inbox', 'accepted', 'returned'].includes(d.status)) actions += `<button class="btn btn-ghost" data-daction="reschedule-ok" data-id="${escapeHtml(d.id)}">批准改期</button><button class="btn btn-ghost" data-daction="reschedule-no" data-id="${escapeHtml(d.id)}">拒绝改期</button>`;
          }
          actions += `<button class="btn btn-ghost" data-daction="workview" data-member="${escapeHtml(d.assigneeId)}">看成员工作区</button>`;
          return row(d, actions);
        }).join('');

    const createHtml = (isManager && !isArchived) ? `
      <section class="dsp-create-section">
        <h3 style="margin:0 0 10px;font-size:15px;">新建派发</h3>
        <div style="display:flex;flex-direction:column;gap:8px;max-width:560px;">
          <input id="dspTitle" placeholder="任务标题" style="padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);">
          <select id="dspAssignee" style="padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);">
            ${members.filter(m => m.userId !== me).map(m => `<option value="${escapeHtml(m.userId)}">${escapeHtml(m.username)}（${escapeHtml(m.role)}）</option>`).join('')}
          </select>
          <input id="dspDeadline" type="date" style="padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);">
          <input id="dspPath" placeholder="建议位置（母任务/母母任务…用 / 分隔，可空）" style="padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);">
          <textarea id="dspBody" rows="2" placeholder="说明（可空）" style="padding:8px;border-radius:6px;border:1px solid var(--border,#ccc);"></textarea>
          <div><button class="btn btn-primary" data-daction="create">派发</button></div>
        </div>
      </section>` : '';

    // dbg14 #5: the view may have been unmounted during the awaits.
    // gbfix 缺陷 2(a)：改为令牌 + 视图名守卫（见 isViewStale）。
    if (isViewStale(self, version)) return;
    self._container.innerHTML = `
      <div class="task-tree" style="display:flex;flex-direction:column;gap:20px;">
        ${isArchived ? `<div style="color:var(--fg-soft);font-size:13px;padding:8px 12px;border:1px solid var(--border,rgba(128,128,128,.25));border-radius:6px;">该工作区已归档，只读 — 写入功能已禁用</div>` : ''}
        ${err ? `<div style="color:var(--danger,#dc2626);">${escapeHtml(err)}</div>` : ''}
        <section><h3 style="margin:0 0 10px;font-size:15px;">派发收件箱（我的）</h3>${mineHtml}</section>
        ${isManager ? `<section><h3 style="margin:0 0 10px;font-size:15px;">派发看板</h3>${managedHtml}<div id="workViewBox" style="margin-top:10px;"></div></section>` : ''}
        ${createHtml}
      </div>`;

    self._container.querySelectorAll('[data-daction]').forEach(btn => {
      btn.addEventListener('click', async () => {
        const a = btn.dataset.daction;
        const id = btn.dataset.id;
        try {
          if (a === 'create') {
            const title = self._container.querySelector('#dspTitle').value.trim();
            const assigneeId = self._container.querySelector('#dspAssignee').value;
            if (!title || !assigneeId) { showDispatchError('标题和接收人必填'); return; }
            const pathRaw = self._container.querySelector('#dspPath').value.trim();
            await window.api.dispatch.create({
              title, assigneeId,
              deadline: self._container.querySelector('#dspDeadline').value || null,
              body: self._container.querySelector('#dspBody').value.trim() || null,
              suggestedParentPath: pathRaw ? pathRaw.split('/').map(s => s.trim()).filter(Boolean) : [],
            });
          } else if (a === 'accept') await window.api.dispatch.accept(id);
          else if (a === 'reject') {
            const reason = window.prompt('拒收理由：');
            if (reason === null) return;
            await window.api.dispatch.reject(id, reason.trim());
          } else if (a === 'deliver') await window.api.dispatch.deliver(id);
          else if (a === 'confirm') await window.api.dispatch.confirm(id);
          else if (a === 'return') {
            const reason = window.prompt('退回理由：');
            if (reason === null) return;
            await window.api.dispatch.returnBack(id, reason.trim());
          } else if (a === 'reschedule') {
            const nd = window.prompt('新的截止日期（YYYY-MM-DD）：');
            if (nd === null) return;
            const reason = window.prompt('改期理由：');
            if (reason === null) return;
            await window.api.dispatch.rescheduleRequest(id, nd.trim(), reason.trim());
          } else if (a === 'reschedule-ok') await window.api.dispatch.rescheduleDecide(id, true);
          else if (a === 'reschedule-no') await window.api.dispatch.rescheduleDecide(id, false);
          else if (a === 'workview') {
            if (isViewStale(self, version)) return;
            const box = self._container.querySelector('#workViewBox');
            if (!box) return;
            const data = await window.api.memberWorkView(ws.id, btn.dataset.member);
            const tasks = Array.isArray(data?.tasks) ? data.tasks : [];
            // gbfix 缺陷 2(a)：成员工作视图是嵌套写屏，写前同样过失效守卫。
            if (isViewStale(self, version)) return;
            box.innerHTML = `<div style="font-size:13px;margin-bottom:6px;">成员工作视图（仅派发来源任务）：</div>` +
              (tasks.length === 0 ? '<div style="color:var(--fg-soft);font-size:13px;">暂无</div>'
                : tasks.map(tk => `<div style="padding:6px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));">${escapeHtml(tk.content)} <span style="color:var(--fg-soft);font-size:12px;">${tk.completed ? '已完成' : (tk.planned ? '已规划' : '待规划' + (tk.unplannedDays != null ? ' · 已停留 ' + escapeHtml(tk.unplannedDays) + ' 天' : ''))}${tk.deadline ? ' · 截止 ' + escapeHtml(tk.deadline) : ''}</span></div>`).join(''));
            return;
          }
          await DispatchView.render({});
        } catch (e) { showDispatchError((window.ModuleApp.friendlyGateError ? window.ModuleApp.friendlyGateError(e) : e?.message) || '操作失败'); }
      });
    });
  });

  // ---------------- 通知收件箱 ----------------
  const KIND_LABEL = { mention: '@提及', assign: '指派', delivery: '交付待确认', dispatch: '派发', due: '到期' };
  const InboxView = baseView('inbox', async (self) => {
    if (!self._container) return;
    const version = ++self._renderVersion;
    // dbg14 #1: archived workspaces are read-only — the mark-read
    // write button is omitted (reads stay).
    const isArchived = Boolean(window.ModuleApp?.WorkspaceArchived);
    const label = self._label || '';
    let items = [];
    let unread = 0;
    let err = '';
    try {
      const data = await window.api.inbox.list(label || undefined);
      items = Array.isArray(data?.items) ? data.items : [];
      unread = data?.unread || 0;
    } catch (e) { err = e?.message || '加载通知失败'; }
    const tabs = ['', 'mention', 'assign', 'delivery', 'dispatch', 'due'].map(k =>
      `<button class="btn ${label === k ? 'btn-primary' : 'btn-ghost'}" data-itab="${k}">${k === '' ? '全部' : KIND_LABEL[k]}</button>`).join('');
    // dbg14 #5: the view may have been unmounted during the await.
    // gbfix 缺陷 2(a)：改为令牌 + 视图名守卫（见 isViewStale）。
    if (isViewStale(self, version)) return;
    self._container.innerHTML = `
      <div class="task-tree" style="display:flex;flex-direction:column;gap:16px;">
        <div style="display:flex;gap:8px;align-items:center;">${tabs}<span style="color:var(--fg-soft);font-size:13px;">未读 ${unread}</span></div>
        ${err ? `<div style="color:var(--danger,#dc2626);">${escapeHtml(err)}</div>` : ''}
        <div>${items.length === 0 ? '<div style="color:var(--fg-soft);font-size:13px;">暂无通知</div>' : items.map(n => `
          <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));display:flex;justify-content:space-between;gap:12px;${n.read ? 'opacity:.6;' : ''}">
            <div style="flex:1;">
              <span style="font-size:12px;color:var(--fg-soft);">${escapeHtml(KIND_LABEL[n.kind] || n.kind)} · ${escapeHtml(fmtTime(n.createdAt))}</span>
              <div>${escapeHtml(n.payload?.title || n.payload?.dispatchId || n.payload?.taskId || '')}</div>
            </div>
            ${(n.read || isArchived) ? '' : `<button class="btn btn-ghost" data-iread="${escapeHtml(n.id)}">标已读</button>`}
          </div>`).join('')}</div>
      </div>`;
    self._container.querySelectorAll('[data-itab]').forEach(b => b.addEventListener('click', () => {
      self._label = b.dataset.itab;
      InboxView.render({});
    }));
    self._container.querySelectorAll('[data-iread]').forEach(b => b.addEventListener('click', async () => {
      try { await window.api.inbox.markRead(b.dataset.iread); } catch {}
      InboxView.render({});
    }));
  });

  // ---------------- 跨工作区合并视图 ----------------
  const MergedView = baseView('merged', async (self) => {
    if (!self._container) return;
    const version = ++self._renderVersion;
    let tasks = [];
    let err = '';
    try {
      const data = await window.api.myTasks();
      tasks = Array.isArray(data?.tasks) ? data.tasks : [];
    } catch (e) { err = e?.message || '加载失败'; }
    // dbg14 #5: the view may have been unmounted during the await.
    // gbfix 缺陷 2(a)：改为令牌 + 视图名守卫（见 isViewStale）。
    if (isViewStale(self, version)) return;
    self._container.innerHTML = `
      <div class="task-tree">
        ${err ? `<div style="color:var(--danger,#dc2626);">${escapeHtml(err)}</div>` : ''}
        ${tasks.length === 0 ? '<div style="color:var(--fg-soft);font-size:13px;">暂无与我相关的任务</div>' : tasks.map(t => `
          <div style="padding:8px 0;border-bottom:1px solid var(--border,rgba(128,128,128,.15));display:flex;justify-content:space-between;gap:12px;">
            <span style="flex:1;${t.completed ? 'text-decoration:line-through;opacity:.6;' : ''}">${escapeHtml(t.content)}</span>
            <span style="font-size:12px;color:${t.overdue ? 'var(--danger,#dc2626)' : 'var(--fg-soft)'};">${escapeHtml(t.workspaceName)}${t.deadline ? ' · ' + escapeHtml(t.deadline) + (t.overdue ? '（逾期）' : '') : ''}${t.status === 'delivered' ? ' · 已交付待确认' : ''}</span>
          </div>`).join('')}
      </div>`;
  });

  window.ModuleApp = window.ModuleApp || {};
  window.ModuleApp.DispatchView = DispatchView;
  window.ModuleApp.InboxView = InboxView;
  window.ModuleApp.MergedView = MergedView;
})();
