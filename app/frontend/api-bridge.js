// api-bridge.js: Tri-Engine Bridge for Electron, Tauri 2.0, and Module Web
// When running in Electron, preload.js provides window.api directly.
// When running in Tauri 2.0, this bridge creates window.api mapping to Tauri invoke & event.
// When running in a browser (window.__TAURI__ absent), it falls back to HTTP POST /api/invoke.
(function () {
  'use strict';
  if (window.api) return;

  let invoke;
  let listen;
  const webListeners = new Map();

  if (window.__TAURI__) {
    const core = window.__TAURI__.core || window.__TAURI__;
    invoke = core.invoke.bind(core);
    const event = window.__TAURI__.event;
    listen = event ? event.listen.bind(event) : () => {};
  } else {
    // 1209d：reminder.html / widget.html 等单页走 api-bridge，但不经过
    // 主界面 app.js 的启动回写；若 localStorage 里还没有 mwWorkspaceId，
    // 多工作区用户的首次调用会 400（workspaceId is required）。桥接层
    // 在此错误上懒解析一次（已存 id 优先、否则首个未删除，与 app.js
    // 同规则）、回写后仅重试一次；其它错误原样抛出，不循环重试。
    const invokeOnce = async (cmd, args = {}, wsOverride) => {
      const res = await fetch('/api/invoke', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(Object.assign({ cmd, args }, (() => { try { const w = wsOverride || localStorage.getItem('mwWorkspaceId') || window.ModuleApp?.CurrentWorkspace?.id; return w ? { workspaceId: w } : {}; } catch { return wsOverride ? { workspaceId: wsOverride } : {}; } })())),
      });
      if (res.status === 401) {
        location.href = '/login';
        throw new Error('unauthorized');
      }
      if (res.status === 428) {
        location.href = '/setup';
        throw new Error('setup required');
      }
      const text = await res.text();
      let data = null;
      if (text) {
        try {
          data = JSON.parse(text);
        } catch {
          throw new Error(text);
        }
      }
      if (!res.ok) {
        const msg = (data && typeof data === 'object' && data.error)
          ? data.error
          : (text || `HTTP ${res.status}`);
        const err = new Error(msg);
        err.status = res.status;
        throw err;
      }
      return data;
    };
    invoke = async (cmd, args = {}) => {
      try {
        return await invokeOnce(cmd, args);
      } catch (e) {
        // Grok debug #3-1: 陈旧 mwWorkspaceId（已进回收站/已删除/
        // 已非成员）同样自愈——单页（reminder/widget/settings）不跑
        // app.js 启动回写，旧逻辑只认缺 id 错误，坏 id 永久失败。
        // 这四类错误都发生在后端 resolve_workspace_id 阶段、命令
        // 未执行，重试一次不会双写。
        const msg = String(e?.message || '');
        const recoverable = msg.includes('workspaceId is required')
          || msg.includes('Workspace is in the trash')
          || msg.includes('Workspace not found')
          || msg.includes('Not a member of requested workspace');
        if (!recoverable) throw e;
        // 只把「解析工作区」这一步的失败折回原始 workspaceId 错误；
        // 解析成功后的第二次 invokeOnce 若失败（校验/归档/500 等），
        // 必须原样抛出——否则用户会被告知「命令没跑过」，而实际
        // 上命令已经跑过、甚至可能已提交。
        let resolvedId = '';
        try {
          // Grok debug #3-2: 在途期间另一标签页可能已写入用户
          // 选定的 id——优先用它，绝不覆盖成列表首个。
          let stored = '';
          try { stored = localStorage.getItem('mwWorkspaceId') || ''; } catch {}
          const r = await fetch('/api/workspaces');
          if (!r.ok) throw e;
          const list = (await r.json())?.workspaces || [];
          const ws = list.find(w => w.id === stored && !w.deletedAt)
            || list.find(w => !w.deletedAt);
          if (!ws) throw e;
          resolvedId = ws.id;
          try { localStorage.setItem('mwWorkspaceId', ws.id); } catch {}
        } catch {
          throw e; // 解析失败时仍报原始的 workspaceId 错误
        }
        // Grok debug #3-3: setItem 可能抛错被吞，解析结果显式
        // 传给重试，不只靠 localStorage 中转。
        return await invokeOnce(cmd, args, resolvedId);
      }
    };
    listen = (eventName, handler) => {
      if (typeof handler !== 'function') return () => {};
      if (!webListeners.has(eventName)) webListeners.set(eventName, []);
      const list = webListeners.get(eventName);
      list.push(handler);
      return () => {
        const idx = list.indexOf(handler);
        if (idx !== -1) list.splice(idx, 1);
      };
    };
  }

  window.api = {
    tasks: {
      getAll: () => invoke('tasks_get_all'),
      getActive: () => invoke('tasks_get_active'),
      getCompleted: () => invoke('tasks_get_completed'),
      create: (task) => invoke('tasks_create', { task }),
      batchCreate: (tasks) => invoke('tasks_batch_create', { tasks }),
      update: (id, updates) => invoke('tasks_update', { id, updates }),
      delete: (id) => invoke('tasks_delete', { id }),
      complete: (id) => invoke('tasks_complete', { id }),
      uncomplete: (id) => invoke('tasks_uncomplete', { id }),
      batchUncomplete: (ids) => invoke('tasks_batch_uncomplete', { ids }),
      batchComplete: (ids) => invoke('tasks_batch_complete', { ids }),
      batchDelete: (ids) => invoke('tasks_batch_delete', { ids }),
      batchSetPriority: (ids, priority) => invoke('tasks_batch_set_priority', { ids, priority }),
      reorder: (items) => invoke('tasks_reorder', { items }),
      cleanup: () => invoke('tasks_cleanup'),
    },
    board: {
      list: (includeDeleted) => invoke('messages_list', { includeDeleted: !!includeDeleted }),
      post: (body, parentId) => invoke('messages_post', parentId ? { body, parentId } : { body }),
      remove: (id) => invoke('messages_delete', { id }),
      restore: (id) => invoke('messages_restore', { id }),
    },
    progress: {
      list: (taskId) => invoke('progress_list', taskId ? { taskId } : {}),
      append: (taskId, body) => invoke('progress_append', { taskId, body }),
    },
    delivery: {
      deliver: (id) => invoke('tasks_deliver', { id }),
      confirm: (id) => invoke('tasks_confirm_delivery', { id }),
      returnBack: (id, reason) => invoke('tasks_return_delivery', { id, reason }),
    },
    proposals: {
      list: () => invoke('proposals_list'),
      create: (title, ops) => invoke('proposals_create', { title, ops }),
      confirm: (id, selected) => invoke('proposals_confirm', selected ? { id, selected } : { id }),
      reject: (id) => invoke('proposals_reject', { id }),
      proposeFromText: (text, parentId) => invoke('ai_propose_tasks', parentId ? { text, parentId } : { text }),
    },
    reviews: {
      list: () => invoke('reviews_list'),
      generate: (periodKind, periodId) => invoke('reviews_generate', periodId ? { periodKind, periodId } : { periodKind }),
      confirm: (id) => invoke('reviews_confirm', { id }),
      setDraft: (id) => invoke('reviews_set_draft', { id }),
    },
    dispatch: {
      list: () => invoke('dispatch_list'),
      create: (d) => invoke('dispatch_create', d),
      accept: (id) => invoke('dispatch_accept', { id }),
      reject: (id, reason) => invoke('dispatch_reject', { id, reason }),
      rescheduleRequest: (id, newDeadline, reason) => invoke('dispatch_reschedule_request', { id, newDeadline, reason }),
      rescheduleDecide: (id, approve) => invoke('dispatch_reschedule_decide', { id, approve }),
      deliver: (id) => invoke('dispatch_deliver', { id }),
      confirm: (id) => invoke('dispatch_confirm', { id }),
      returnBack: (id, reason) => invoke('dispatch_return', { id, reason }),
    },
    inbox: {
      list: async (label) => {
        const r = await fetch('/api/inbox' + (label ? ('?label=' + encodeURIComponent(label)) : ''));
        if (!r.ok) throw new Error('inbox HTTP ' + r.status);
        return r.json();
      },
      markRead: async (id) => {
        const r = await fetch('/api/inbox/read', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ id }) });
        if (!r.ok) throw new Error('inbox read HTTP ' + r.status);
        return r.json();
      },
    },
    myTasks: async () => {
      const r = await fetch('/api/my_tasks');
      if (!r.ok) throw new Error('my_tasks HTTP ' + r.status);
      return r.json();
    },
    memberWorkView: async (workspaceId, memberId) => {
      const r = await fetch('/api/member_work_view?workspaceId=' + encodeURIComponent(workspaceId) + '&memberId=' + encodeURIComponent(memberId));
      if (!r.ok) throw new Error('member_work_view HTTP ' + r.status);
      return r.json();
    },
    reports: {
      list: () => invoke('reports_list'),
      get: (weekId) => invoke('reports_get', { weekId }),
      generate: (weekId) => invoke('reports_generate', { weekId }),
      currentWeekId: () => invoke('reports_current_week_id'),
      lastWeekId: () => invoke('reports_last_week_id'),
      delete: (weekId) => invoke('reports_delete', { weekId }),
      update: (weekId, updates) => invoke('reports_update', { weekId, updates }),
    },
    writeClipboard: (text) => invoke('clipboard_write', { text }),
    config: {
      get: () => invoke('config_get'),
      update: (updates) => invoke('config_update', { updates }),
    },
    gantt: {
      data: () => invoke('gantt_data'),
      exportExcel: (projectScopeIds) => invoke('gantt_export_excel', {
        projectScopeIds: Array.isArray(projectScopeIds) ? projectScopeIds : [],
      }),
      exportCsv: (projectScopeIds) => invoke('gantt_export_csv', {
        projectScopeIds: Array.isArray(projectScopeIds) ? projectScopeIds : [],
      }),
      requestSavePath: () => invoke('gantt_request_save_path'),
      writeImageBuffer: (filePath, arrayBuffer, token) => {
        const bytes = Array.from(new Uint8Array(arrayBuffer));
        return invoke('gantt_write_image_buffer', { filePath, data: bytes, token });
      },
    },
    backups: {
      list: () => invoke('backups_list'),
      restore: (id) => invoke('backups_restore', { id }),
    },
    undo: {
      list: () => invoke('undo_list'),
      canUndo: () => invoke('undo_can_undo'),
      undo: () => invoke('undo_undo'),
      clear: () => invoke('undo_clear'),
    },
    debug: {
      dataPath: () => invoke('debug_data_path'),
    },
    dialog: {
      confirm: (options) => invoke('dialog_confirm', { options: options || {} }),
    },
    data: {
      export: () => invoke('data_export'),
      readFile: () => invoke('data_read_file'),
      import: (snapshot, mode) => invoke('data_import', { snapshot, mode }),
    },
    notes: {
      list: () => invoke('notes_list'),
      create: (input) => invoke('notes_create', { input }),
      update: (id, updates) => invoke('notes_update', { id, updates }),
      delete: (id) => invoke('notes_delete', { id }),
      reorder: (items) => invoke('notes_reorder', { items }),
    },
    widget: {
      toggle: () => invoke('widget_toggle'),
      status: () => invoke('widget_status'),
      focusMain: () => invoke('widget_focus_main'),
      setAlwaysOnTop: (flag) => invoke('widget_set_always_on_top', { flag }),
      getPinned: () => invoke('widget_get_pinned'),
    },
    hotkey: {
      set: (key) => invoke('hotkey_set', { key }),
      get: () => invoke('hotkey_get'),
    },
    reminder: {
      getPayload: (opts) => invoke('reminder_get_payload', { opts: opts || {} }),
      openPanel: (opts) => invoke('reminder_open_panel', { opts: opts || {} }),
      focusTask: (id) => invoke('reminder_focus_task', { id }),
      onShow: (callback) => {
        listen('reminder-show', (e) => callback(e.payload));
      },
    },
    window: {
      hide: () => invoke('window_hide'),
      close: () => invoke('window_hide'),
    },
    app: {
      version: () => invoke('app_version'),
      updateTrayLanguage: (lang) => invoke('app_update_tray_language', { lang }),
      openSettings: () => invoke('app_open_settings'),
    },
    ai: {
      getConfig: () => invoke('ai_get_config'),
      saveConfig: (config) => invoke('ai_save_config', { input: config }),
      listModels: (config) => invoke('ai_list_models', { input: config || null }),
      testConnection: (config) => invoke('ai_test_connection', { input: config || null }),
      generateWeeklyReport: (weekId, language) => invoke('ai_generate_weekly_report', { weekId, language }),
      breakdownTask: (taskId, instruction, maxTasks, language) => invoke('ai_breakdown_task', { taskId, instruction, maxTasks, language }),
      notesToTasks: (noteId, language) => invoke('ai_notes_to_tasks', { noteId, language }),
    },
    onDataChange: (callback) => {
      listen('data-changed', (e) => callback(e.payload));
    },
    onReminderNavigate: (callback) => {
      listen('reminder-navigate-task', (e) => callback(e.payload));
    },
  };

  // ---- Web-only overrides: browser-native replacements for desktop file/dialog APIs ----
  if (!window.__TAURI__) {
    // ---- Live sync: poll the data-file version; when another client (an
    // agent over MCP, another tab) changes the data, replay the desktop's
    // EXTERNAL_DATA_CHANGED event so the app refreshes itself. Own writes
    // re-baseline the version so a tab never "refreshes itself".
    let lastDataVersion = null;
    let pollInFlight = false;
    const isUsableDataVersion = (v) => typeof v === 'string' && v !== '' && v !== 'none' && v !== 'unreadable';
    const rawInvoke = invoke;
    invoke = async (cmd, args = {}) => {
      const out = await rawInvoke(cmd, args);
      if (!/(get|list|export|payload|status|version)/.test(cmd)) {
        try {
          const r = await fetch('/api/data_version');
          if (r.ok) {
            const d = await r.json();
            if (d && isUsableDataVersion(d.version)) lastDataVersion = d.version;
          }
        } catch (e) { /* ignore */ }
      }
      return out;
    };
    const pollDataVersion = async () => {
      if (document.hidden) return;
      if (pollInFlight) return;
      pollInFlight = true;
      try {
        const res = await fetch('/api/data_version');
        if (!res.ok) return;
        const data = await res.json();
        const v = data && data.version;
        if (!isUsableDataVersion(v)) return;
        if (lastDataVersion === null) { lastDataVersion = v; return; }
        if (v !== lastDataVersion) {
          lastDataVersion = v;
          const handlers = webListeners.get('data-changed') || [];
          handlers.slice().forEach((h) => {
            try { h({ payload: { action: 'EXTERNAL_DATA_CHANGED' } }); } catch (e) { /* ignore */ }
          });
        }
      } catch (e) { /* offline etc. */ }
      finally {
        pollInFlight = false;
      }
    };
    setInterval(pollDataVersion, 15000);
    document.addEventListener('visibilitychange', () => { if (!document.hidden) pollDataVersion(); });
    pollDataVersion();

    const downloadBlob = (blob, filename) => {
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 4000);
    };
    const b64ToBlob = (b64, type) => {
      const CHUNK = 0x8000;
      const parts = [];
      for (let offset = 0; offset < b64.length; offset += CHUNK) {
        const bin = atob(b64.slice(offset, offset + CHUNK));
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        parts.push(bytes);
      }
      return new Blob(parts, { type });
    };

    window.api.writeClipboard = async (text) => {
      try {
        await navigator.clipboard.writeText(text);
      } catch {
        const ta = document.createElement('textarea');
        ta.value = text;
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        ta.remove();
      }
      return true;
    };

    window.api.dialog.confirm = async (options) => {
      const o = options || {};
      const msg = o.message || '确定要继续吗？';
      const full = o.detail ? msg + '\n\n' + o.detail : msg;
      return window.confirm(full);
    };

    window.api.data.export = async () => {
      const res = await invoke('data_export');
      if (res && res.ok && typeof res.content === 'string') {
        downloadBlob(new Blob([res.content], { type: 'application/json' }), res.filename || '数据备份.json');
        return { ok: true, path: res.filename, tasks: res.tasks };
      }
      return res;
    };

    window.api.data.readFile = () => new Promise((resolve) => {
      const input = document.createElement('input');
      input.type = 'file';
      input.accept = '.json,application/json';
      input.onchange = async () => {
        const file = input.files && input.files[0];
        if (!file) { resolve({ ok: false, canceled: true }); return; }
        try {
          const raw = await file.text();
          const snapshot = JSON.parse(raw);
          const taskCount = snapshot && Array.isArray(snapshot.tasks) ? snapshot.tasks.length : 0;
          resolve({ ok: true, path: file.name, snapshot, taskCount });
        } catch (e) {
          resolve({ ok: false, error: String(e) });
        }
      };
      input.oncancel = () => resolve({ ok: false, canceled: true });
      input.click();
    });

    window.api.gantt.requestSavePath = async () => {
      const d = new Date();
      const stamp = d.getFullYear() + String(d.getMonth() + 1).padStart(2, '0') + String(d.getDate()).padStart(2, '0');
      return { filePath: '甘特图-' + stamp + '.png' };
    };

    window.api.gantt.writeImageBuffer = async (filePath, arrayBuffer) => {
      downloadBlob(new Blob([arrayBuffer], { type: 'image/png' }), filePath || 'gantt.png');
      return { success: true, path: filePath };
    };

    window.api.gantt.exportCsv = async (projectScopeIds) => {
      const res = await invoke('gantt_export_csv', { projectScopeIds: Array.isArray(projectScopeIds) ? projectScopeIds : [] });
      if (res && res.success && res.base64) {
        downloadBlob(b64ToBlob(res.base64, 'text/csv'), res.filename || 'gantt.csv');
        return { success: true, path: res.filename, count: res.count };
      }
      return res;
    };

    window.api.gantt.exportExcel = async (projectScopeIds) => {
      const res = await invoke('gantt_export_excel', { projectScopeIds: Array.isArray(projectScopeIds) ? projectScopeIds : [] });
      if (res && res.success && res.base64) {
        downloadBlob(b64ToBlob(res.base64, 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet'), res.filename || 'gantt.xlsx');
        return { success: true, path: res.filename, count: res.count };
      }
      return res;
    };
  }
})();
