// Module — 控制器：拖拽引擎 (Controller)
(function() {

  function tr(key, fallback, params) {
    const I18n = window.ModuleApp && window.ModuleApp.I18n;
    if (I18n && typeof I18n.t === 'function') {
      if (typeof I18n.hasKey !== 'function' || I18n.hasKey(key)) {
        return I18n.t(key, params);
      }
    }
    let text = fallback || key;
    if (params && typeof text === 'string') {
      text = text.replace(/\{(\w+)\}/g, (m, k) =>
        Object.prototype.hasOwnProperty.call(params, k) && params[k] !== undefined && params[k] !== null
          ? String(params[k])
          : m
      );
    }
    return text;
  }

  // 后端 gate 的已知英文原文 → 用户可读中文（未知错误原样透传 message）
  // 覆盖审计（2026-12-09，grokbot 1209b）：gate.rs 全部用户可达文案 +
  // store 嵌套上限 + collab 动作错误，凡创建/移动/删除/完成/交付路径能
  // 弹出的英文都在此映射；顺序必须具体在前、通用在后。映射只作用于
  // 展示层，后端原文不变（API/MCP 消费者仍拿原文）。
  function friendlyGateError(err) {
    const msg = (err && err.message) || String(err || '');
    const depth = msg.match(/can only create tasks at depth 4-5 \(got depth (\d+)\)/i);
    if (depth) return `项目成员只能在四、五级新建任务（当前层级为 ${depth[1]} 级）`;
    if (/can only create tasks at depth/i.test(msg)) return '项目成员只能在四、五级新建任务';
    if (/outside member's @ ancestor chain/i.test(msg)) return '所选父任务不在你可建的任务范围内（不在你的 @ 任务链上）';
    if (/cannot create root-level/i.test(msg)) return '项目成员不能新建根任务，只能在四、五级任务下新建';
    if (/cannot create pre-delivered/i.test(msg)) return '项目成员新建的任务不能直接设为已交付状态';
    if (/cannot create completed tasks/i.test(msg)) return '项目成员新建的任务不能直接设为已完成状态';
    if (/may only assign tasks to themselves/i.test(msg)) return '项目成员只能把任务指派给自己';
    if (/can only edit their own tasks/i.test(msg)) return '项目成员只能编辑自己的任务';
    if (/can only edit their own notes/i.test(msg)) return '项目成员只能编辑自己的备忘';
    if (/can only delete their own notes/i.test(msg)) return '项目成员只能删除自己的备忘';
    if (/can only delete their own messages/i.test(msg)) return '项目成员只能删除自己的留言';
    if (/can only deliver their own tasks/i.test(msg)) return '项目成员只能交付自己的任务';
    if (/can only append progress to their own tasks/i.test(msg)) return '项目成员只能给自己的任务追加进度';
    if (/cannot change assignees/i.test(msg)) return '项目成员不能修改任务负责人';
    if (/members cannot move tasks/i.test(msg)) return '项目成员不能移动任务';
    if (/cannot restore deleted messages/i.test(msg)) return '项目成员不能恢复已删除的留言';
    if (/must use 'tasks_deliver'/i.test(msg)) return '项目成员需通过「交付」来完成任务（需项目经理确认）';
    if (/cannot use 'tasks_reorder'/i.test(msg)) return '项目成员没有调整任务层级的权限';
    if (/cannot set '/i.test(msg)) return '项目成员没有权限修改该字段';
    if (/Mode 1 members cannot use/i.test(msg)) return '项目成员没有此操作权限';
    if (/enforces a single root/i.test(msg)) return '项目工作区只能有一个根任务，请在现有根任务下添加子任务';
    if (/maximum nesting level/i.test(msg)) return '已达到最大嵌套层级，无法再添加子任务';
    if (/Parent task not found/i.test(msg)) return '父任务不存在';
    if (/Parent message not found/i.test(msg)) return '要回复的留言不存在';
    if (/Task not found/i.test(msg)) return '任务不存在';
    if (/Note not found/i.test(msg)) return '备忘不存在';
    if (/Message not found/i.test(msg)) return '留言不存在';
    if (/Dispatch not found/i.test(msg)) return '派发不存在';
    if (/Report not found/i.test(msg)) return '周报不存在';
    if (/Only the dispatch assignee/i.test(msg)) return '只有派发的接收人可以执行此操作';
    if (/Cannot (accept|reject|deliver|confirm|return) a dispatch in status/i.test(msg)) return '当前派发状态不允许此操作';
    if (/Task is already completed/i.test(msg)) return '任务已经完成';
    if (/Task is already delivered/i.test(msg)) return '任务已经交付';
    if (/not in delivered state/i.test(msg)) return '任务还未交付，不能确认完成';
    if (/Return reason cannot be empty/i.test(msg)) return '退回时必须填写理由';
    // grokbot 1209c：拒收/改期两条派发理由校验漏映射——同为后端
    // 英文原文经 collab2.js 的 alert 透传；退回一条早有映射，
    // 这两条补齐后三条口径一致（另补同族：改期理由过长、新截止
    // 日为空、派发标题为空、改期状态不允许）。
    if (/Reject reason cannot be empty/i.test(msg)) return '拒收理由不能为空';
    if (/Reschedule reason cannot be empty/i.test(msg)) return '改期理由不能为空';
    if (/Reschedule reason exceeds/i.test(msg)) return '改期理由过长（上限 4000 字）';
    if (/New deadline cannot be empty/i.test(msg)) return '新的截止日期不能为空';
    if (/Dispatch title cannot be empty/i.test(msg)) return '派发标题不能为空';
    if (/Dispatch title exceeds/i.test(msg)) return '派发标题过长（上限 500 字）';
    if (/Dispatch body exceeds/i.test(msg)) return '派发说明过长（上限 4000 字）';
    if (/Cannot request reschedule while dispatch is/i.test(msg)) return '当前派发状态不允许申请改期';
    if (/Cannot decide reschedule while dispatch is/i.test(msg)) return '当前派发状态不允许裁定改期';
    if (/A reschedule request is already pending/i.test(msg)) return '已有一条改期申请待裁定';
    if (/No reschedule request/i.test(msg)) return '没有待裁定的改期申请';
    if (/Reschedule request already decided/i.test(msg)) return '改期申请已被裁定';
    if (/Invalid dispatch priority/i.test(msg)) return '派发优先级无效';
    if (/Dispatch assignee is not a member/i.test(msg)) return '派发接收人不是本工作区成员';
    if (/Reject reason exceeds/i.test(msg)) return '拒收理由过长（上限 4000 字）';
    if (/Return reason exceeds/i.test(msg)) return '退回理由过长（上限 4000 字）';
    if (/cannot grant elevated roles/i.test(msg)) return '不能通过成员邀请授予更高角色';
    if (/workspaceId is required/i.test(msg)) return '未指定当前工作区，请先到工作区页切换';
    if (/Message body cannot be empty/i.test(msg)) return '留言内容不能为空';
    if (/Message body exceeds/i.test(msg)) return '留言内容过长（上限 4000 字）';
    if (/Progress body cannot be empty/i.test(msg)) return '进度内容不能为空';
    if (/Progress body exceeds/i.test(msg)) return '进度内容过长（上限 4000 字）';
    if (/Cannot reply to a deleted message/i.test(msg)) return '不能回复已删除的留言';
    if (/Cannot reply to a reply/i.test(msg)) return '留言最多两层，不能继续回复';
    if (/Message is already deleted/i.test(msg)) return '该留言已被删除';
    if (/Message is not deleted/i.test(msg)) return '该留言未被删除，不能恢复';
    if (/Only the PM can remove an admin/i.test(msg)) return '只有项目经理可以移除管理员';
    if (/workspace creator cannot be removed/i.test(msg)) return '不能移除工作区创建者';
    if (/PM\/owner cannot be removed/i.test(msg)) return '不能移除项目经理（工作区所有者）';
    if (/hidden Squad creator/i.test(msg)) return '只有小队创建者可以解散小队或移除成员';
    if (/lacks remove-member capability/i.test(msg)) return '当前角色没有移除成员的权限';
    if (/Not a member of requested workspace/i.test(msg)) return '你不是该工作区的成员';
    if (/User belongs to no workspaces/i.test(msg)) return '当前账号还没有任何工作区';
    if (/Workspace is archived/i.test(msg)) return '工作区已归档，当前为只读';
    if (/Workspace is in the trash/i.test(msg)) return '工作区已在回收站中';
    if (/Workspace not found/i.test(msg)) return '工作区不存在';
    if (/lacks capability DataExport/i.test(msg)) return '项目成员不能导出整个工作区数据，请联系项目经理或管理员';
    if (/lacks capability/i.test(msg)) return '当前角色没有此操作权限';
    return msg;
  }
  // grokbot 1209 问题二：映射表共享给 task-controller 的创建/提升
  // 失败提示，避免同一条 gate 英文在不同入口一处中文一处原文。
  window.ModuleApp = window.ModuleApp || {};
  window.ModuleApp.friendlyGateError = friendlyGateError;

  const DragController = {

    _state: null,
    _deps: null,    // { loadTasks, loadNotes, render, refreshUndoUI }
    _dragData: null,
    _bound: false,

    init(stateRef, deps) {
      this._state = stateRef;
      this._deps = deps;
      this.attachHandlers();
    },

    _resolveDropTarget(row, clientX, clientY, state) {
      const targetId = row.dataset.id;
      const Tc = window.ModuleApp.TaskController;
      // 禁止读 DOM data-level：morphdom 增量后可能过期；一律从 parentId 链重算
      const targetTask = state.tasks.find(x => x.id === targetId);
      const targetLevel = Tc?.getTaskLevel?.(targetTask) ?? 0;
      const rect = row.getBoundingClientRect();
      const ratio = rect.height > 0 ? (clientY - rect.top) / rect.height : 0.5;
      const scopeIds = state.projectScopeIds || [];
      const isScopedProjectRoot = scopeIds.length > 0 && scopeIds.includes(targetId);

      let parentId = null;
      let level = targetLevel;
      let visualClass = 'drag-over-child';
      let indentPx = null;
      let insertMode = 'first-child';
      let afterTaskId = targetId;

      if (ratio < 0.25) {
        // 项目作用域下：对项目根的「上方同级」会变成全局顶层并消失 → 改为挂到该项目下
        if (isScopedProjectRoot) {
          parentId = targetId;
          level = targetLevel + 1;
          visualClass = 'drag-over-child';
          insertMode = 'first-child';
        } else {
          parentId = targetTask ? targetTask.parentId : null;
          level = targetLevel;
          visualClass = 'drag-over-top';
          insertMode = 'before';
        }
      } else if (ratio > 0.75) {
        if (isScopedProjectRoot) {
          parentId = targetId;
          level = targetLevel + 1;
          visualClass = 'drag-over-child';
          insertMode = 'first-child';
        } else {
          const collapsedSet = state.collapsed || state.collapsedIds;
          const isCollapsed = collapsedSet instanceof Set
            ? collapsedSet.has(targetId)
            : (Array.isArray(collapsedSet) ? collapsedSet.includes(targetId) : false);
          const forceExpand = !!(state.search && state.search.trim());
          const hasVisibleChildren = (forceExpand || !isCollapsed) &&
            state.tasks.some(t => t.parentId === targetId && !t.completed);

          if (hasVisibleChildren) {
            // 展开的父任务下方紧邻其第一个子任务：落点应成为其第一个子任务
            parentId = targetId;
            level = targetLevel + 1;
            visualClass = 'drag-over-bottom';
            indentPx = (targetLevel + 1) * 20;
            insertMode = 'first-child';
          } else {
            const offsetX = clientX - rect.left;
            const baseIndentX = targetLevel * 20;
            let finalIndent = targetLevel;
            if (offsetX > baseIndentX + 36) {
              finalIndent = targetLevel + 1;
            } else if (offsetX < baseIndentX - 28 && targetLevel > 0) {
              const stepsLeft = Math.floor((baseIndentX - offsetX + 28) / 20);
              finalIndent = Math.max(0, targetLevel - Math.max(1, stepsLeft));
            }
            visualClass = 'drag-over-bottom';
            indentPx = finalIndent * 20;

            if (finalIndent > targetLevel) {
              parentId = targetId;
              level = targetLevel + 1;
              insertMode = 'first-child';
            } else {
              const stepUp = targetLevel - finalIndent;
              let cursorTask = targetTask;
              let guard = 0;
              while (cursorTask && cursorTask.parentId && guard < stepUp && guard < 10) {
                cursorTask = state.tasks.find(t => t.id === cursorTask.parentId);
                guard++;
              }
              parentId = cursorTask ? cursorTask.parentId : null;
              level = finalIndent;
              insertMode = 'after';
              afterTaskId = cursorTask ? cursorTask.id : targetId;
            }
          }
        }
      } else {
        parentId = targetId;
        level = targetLevel + 1;
        visualClass = 'drag-over-child';
        insertMode = 'first-child';
      }

      return {
        targetId,
        targetTask,
        targetLevel,
        ratio,
        scopeIds,
        isScopedProjectRoot,
        parentId,
        level,
        visualClass,
        indentPx,
        insertMode,
        afterTaskId
      };
    },

    attachHandlers() {
      if (this._bound) return;
      this._bound = true;

      const vc = document.getElementById('viewContainer');
      if (!vc) return;

      vc.addEventListener('dragstart', e => {
        // 防止点击操作按钮、折叠箭头、输入框或便签标记时误触发拖拽
        if (e.target.closest('button, input, select, textarea, .task-actions, .task-toggle, .notes-indicator')) {
          e.preventDefault();
          return;
        }

        // Mode1（项目）成员在后端就没有 reorder/move 权限：与其让拖拽
        // 全程走完、drop 时才报英文后端原文，不如在 dragstart 就拦下
        // 并给中文提示。
        const wsNow = window.ModuleApp.CurrentWorkspace;
        if (wsNow && wsNow.mode === 'project' && wsNow.role === 'member') {
          const isTaskRow = e.target.closest('.task-row[draggable="true"]');
          const isNoteRow = e.target.closest('.note-item[draggable="true"]');
          if (isTaskRow || isNoteRow) {
            e.preventDefault();
            const now = Date.now();
            if (now - (this._memberDragToastAt || 0) > 3000) {
              this._memberDragToastAt = now;
              window.ModuleApp.Toast.show(
                isTaskRow
                  ? tr('drag.memberTaskForbidden', '项目成员不能拖动调整任务顺序或层级，如需调整请联系 PM 或管理员')
                  : tr('drag.memberNoteForbidden', '项目成员不能拖动调整备忘顺序'),
                'warning');
            }
            return;
          }
        }

        const noteRow = e.target.closest('.note-item[draggable="true"]');
        if (noteRow) {
          this._dragData = { id: noteRow.dataset.noteId, type: 'note' };
          this._dragInvalid = false;
          noteRow.classList.add('dragging');
          e.dataTransfer.effectAllowed = 'move';
          return;
        }
        const row = e.target.closest('.task-row[draggable="true"]');
        if (!row) return;
        const id = row.dataset.id;
        const level = parseInt(row.dataset.level, 10);
        this._dragData = { id, level, originalLevel: level, type: 'task' };
        this._dragInvalid = false;
        row.classList.add('dragging');
        e.dataTransfer.effectAllowed = 'move';
        e.dataTransfer.setData('text/plain', id);
      });

      vc.addEventListener('dragend', e => {
        document.querySelectorAll('.task-row.dragging, .note-item.dragging').forEach(el => el.classList.remove('dragging'));
        document.querySelectorAll('.drag-over-top, .drag-over-bottom, .drag-over-child, .drag-over-invalid').forEach(el => {
          el.classList.remove('drag-over-top', 'drag-over-bottom', 'drag-over-child', 'drag-over-invalid');
          el.style.removeProperty('--drag-indent');
          delete el.dataset.dropHint;
        });
        this._dragData = null;
        this._dragInvalid = false;
      });

      vc.addEventListener('dragover', e => {
        if (!this._dragData) return;
        e.preventDefault();
        const row = e.target.closest('.task-row[draggable="true"]');
        if (!row) return;

        const state = this._state.state;
        const Tc = window.ModuleApp.TaskController;
        const dropInfo = this._resolveDropTarget(row, e.clientX, e.clientY, state);
        const { targetId, scopeIds, parentId: previewParentId, level: previewLevel, visualClass, indentPx } = dropInfo;

        document.querySelectorAll('.drag-over-top, .drag-over-bottom, .drag-over-child, .drag-over-invalid').forEach(el => {
          el.classList.remove('drag-over-top', 'drag-over-bottom', 'drag-over-child', 'drag-over-invalid');
          el.style.removeProperty('--drag-indent');
        });

        row.classList.add(visualClass);
        if (visualClass === 'drag-over-child') {
          row.dataset.dropHint = tr('drag.willBecomeChild', '将成为子任务');
        } else {
          delete row.dataset.dropHint;
        }
        if (indentPx !== null) {
          row.style.setProperty('--drag-indent', indentPx + 'px');
        }

        // 非法落点：超层级上限 / 拖到自身或后代 / 拖出当前项目作用域 → 红线禁投
        let invalid = false;
        const PS = window.ModuleApp.ProjectScope;
        const maxLv = window.ModuleApp.effectiveMaxLevel ? window.ModuleApp.effectiveMaxLevel() : 4;
        const subtreeDepth = Tc?.getSubtreeMaxDepth?.(this._dragData.id) ?? 0;
        if (previewLevel + subtreeDepth > maxLv) invalid = true;
        if (previewParentId === this._dragData.id) invalid = true;
        if (PS && !PS.staysInProjectScope(state.tasks, scopeIds, previewParentId)) invalid = true;
        if (previewParentId) {
          let cursor = previewParentId;
          const visited = new Set();
          while (cursor && !visited.has(cursor)) {
            visited.add(cursor);
            if (cursor === this._dragData.id) { invalid = true; break; }
            const p = state.tasks.find(t => t.id === cursor);
            if (!p) break;
            cursor = p.parentId;
          }
        }
        if (targetId === this._dragData.id) invalid = true;

        if (invalid) {
          row.classList.add('drag-over-invalid');
          e.dataTransfer.dropEffect = 'none';
          this._dragInvalid = true;
        } else {
          e.dataTransfer.dropEffect = 'move';
          this._dragInvalid = false;
        }
      });

      vc.addEventListener('dragleave', e => {
        const row = e.target.closest('.task-row[draggable="true"]');
        if (row) row.classList.remove('drag-over-top', 'drag-over-bottom', 'drag-over-child', 'drag-over-invalid');
      });

      vc.addEventListener('drop', async e => {
        if (!this._dragData) return;
        e.preventDefault();
        const state = this._state.state;

        // === 便签重排 ===
        if (this._dragData.type === 'note') {
          const noteRow = e.target.closest('.note-item');
          if (!noteRow) { this._dragData = null; return; }
          const targetId = noteRow.dataset.noteId;
          if (this._dragData.id === targetId) { this._dragData = null; return; }

          const sourceNote = state.notes.find(n => n.id === this._dragData.id);
          const targetNote = state.notes.find(n => n.id === targetId);
          if (!sourceNote || !targetNote || sourceNote.pinned !== targetNote.pinned) {
            window.ModuleApp.Toast.show(tr('toast.saveFailed', '置顶便签与普通便签不能交叉排序', { error: '' }), 'warning');
            this._dragData = null; return;
          }

          const groupNotes = state.notes.filter(n => n.pinned === sourceNote.pinned);
          const sourceIdx = groupNotes.findIndex(n => n.id === this._dragData.id);
          const targetIdx = groupNotes.findIndex(n => n.id === targetId);

          const reorderedGroup = [...groupNotes];
          const [moved] = reorderedGroup.splice(sourceIdx, 1);
          let adjustedTargetIdx = targetIdx;
          if (sourceIdx < targetIdx) adjustedTargetIdx--;
          reorderedGroup.splice(adjustedTargetIdx, 0, moved);

          const items = reorderedGroup.map((n, i) => ({ id: n.id, order: i }));
          try {
            await window.api.notes.reorder(items);
            // 跳过 sender 后发起方必须本地刷新（广播只推 widget/对端）
            await this._deps.loadNotes();
            await this._deps.refreshUndoUI();
            this._deps.render();
          } finally {
            this._dragData = null;
          }
          return;
        }

        // === 任务树重排 ===
        // 类型强校验：防止非任务拖拽数据穿透
        if (this._dragData.type !== 'task') { this._dragData = null; return; }
        const targetRow = e.target.closest('.task-row[draggable="true"]');
        if (!targetRow) { this._dragData = null; return; }

        const dropInfo = this._resolveDropTarget(targetRow, e.clientX, e.clientY, state);
        const { targetId, scopeIds, parentId: newParentId, level: newLevel } = dropInfo;

        document.querySelectorAll('.drag-over-top, .drag-over-bottom, .drag-over-child')
          .forEach(el => el.classList.remove('drag-over-top', 'drag-over-bottom', 'drag-over-child'));

        if (targetId === this._dragData.id) { this._dragData = null; return; }
        if (this._dragInvalid) {
          window.ModuleApp.Toast.show(tr('hierarchy.maxLevelReached', '不能放到这里（层级超限或会形成环）'), 'error');
          this._dragData = null;
          this._dragInvalid = false;
          return;
        }

        // 项目作用域：任何会拖出当前项目的落点一律拒绝（含左缩进升到全局顶层）
        const PS = window.ModuleApp.ProjectScope;
        if (PS && !PS.staysInProjectScope(state.tasks, scopeIds, newParentId)) {
          window.ModuleApp.Toast.show(tr('hierarchy.maxLevelReached', '当前项目视图下不能移出该项目（会变成看不到的顶层任务）'), 'warning');
          this._dragData = null; return;
        }

        // 复用 TaskController 的层级校验工具
        const Tc = window.ModuleApp.TaskController;
        const subtreeDepth = Tc.getSubtreeMaxDepth(this._dragData.id);

        const maxLv = window.ModuleApp.effectiveMaxLevel();
        if (newLevel + subtreeDepth > maxLv) {
          window.ModuleApp.Toast.show(tr('hierarchy.maxLevelReached', '该任务已到最深层级'), 'error');
          this._dragData = null; return;
        }
        if (newParentId && newParentId === this._dragData.id) {
          window.ModuleApp.Toast.show(tr('hierarchy.maxLevelReached', '不能将任务设为自己子任务'), 'error');
          this._dragData = null; return;
        }

        // 环路检查
        if (newParentId) {
          let cursor = newParentId;
          const visited = new Set();
          while (cursor && !visited.has(cursor)) {
            visited.add(cursor);
            if (cursor === this._dragData.id) {
              window.ModuleApp.Toast.show(tr('hierarchy.maxLevelReached', '不能将任务拖到后代下'), 'error');
              this._dragData = null; return;
            }
            const p = state.tasks.find(t => t.id === cursor);
            if (!p) break;
            cursor = p.parentId;
          }
        }

        // 计算 newOrder
        const siblings = state.tasks
          .filter(t => t.parentId === newParentId && t.id !== this._dragData.id)
          .sort((a, b) => (a.order || 0) - (b.order || 0));
        let newOrder = 0;

        if (siblings.length !== 0) {
          if (dropInfo.insertMode === 'before') {
            const idx = siblings.findIndex(s => s.id === targetId);
            const refOrder = idx >= 0 ? (siblings[idx].order || 0) : (siblings[0].order || 0);
            newOrder = idx <= 0 ? refOrder - 0.5 : (((siblings[idx - 1].order || 0) + refOrder) / 2);
          } else if (dropInfo.insertMode === 'after') {
            const refId = dropInfo.afterTaskId || targetId;
            const idx = siblings.findIndex(s => s.id === refId);
            const refOrder = idx >= 0 ? (siblings[idx].order || 0) : (siblings[siblings.length - 1].order || 0);
            newOrder = (idx === -1 || idx >= siblings.length - 1)
              ? (refOrder + 1)
              : ((refOrder + (siblings[idx + 1].order || 0)) / 2);
          } else {
            newOrder = (siblings[0].order || 0) - 0.5;
          }
        }

        try {
          await window.api.tasks.reorder([{ id: this._dragData.id, parentId: newParentId, order: newOrder }]);
          await this._deps.loadTasks();

          if (state.view === 'hierarchy') {
            const vc2 = document.getElementById('viewContainer');
            if (vc2) {
              const st = vc2.scrollTop, sl = vc2.scrollLeft;
              vc2.replaceChildren();
              // REPLACE_FORCE：结构已变，禁止 morph 错配
              window.ModuleApp.HierarchyView.render(this._state.state, 'REPLACE_FORCE');
              vc2.scrollTop = st; vc2.scrollLeft = sl;
            }
          } else {
            this._deps.render();
          }
          await this._deps.refreshUndoUI();
          window.ModuleApp.Toast.show(tr('toast.taskUpdated', '已调整层级'), 'success');
        } catch (err) {
          window.ModuleApp.Toast.show(tr('toast.saveFailed', '调整失败：{error}', { error: friendlyGateError(err) }), 'error');
        } finally {
          this._dragData = null;
        }
      });
    }
  };

  window.ModuleApp = window.ModuleApp || {};
  window.ModuleApp.DragController = DragController;
})();
