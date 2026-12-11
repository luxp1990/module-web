# module-web 命令分类（多用户 Phase 1 工期定准，2026-12-06）

来源：app/src/main.rs invoke 分发（约 56 个命令）+ store.rs 实现核对。

## A. 只读（约 22 个，多用户只需加工作区上下文）
tasks_get_all/active/completed、notes_list、config_get、gantt_data、reports_list/get/current_week_id/last_week_id、undo_list/can_undo、backups_list、debug_data_path、data_export、gantt_export_csv/excel、reminder_get_payload、ai_test_connection/list_models，及 widget/hotkey/window/app 系列桩命令。

## B. 字段补丁 / 按 ID 操作（约 20 个，天然适合 last-write-wins）
tasks_create、tasks_batch_create、tasks_update（字段 map）、tasks_delete、tasks_complete/uncomplete、tasks_batch_complete/uncomplete/delete/set_priority、notes_create/update/delete、config_update（字段 map，但属个人配置，须按用户拆）、reports_generate/delete/update、ai_save_config（个人）、ai_generate_weekly_report/breakdown_task/notes_to_tasks（最终落为创建/更新）。

## C. 列表回写但服务端逐项应用（2 个，中风险）
tasks_reorder、notes_reorder：客户端传 items 列表，服务端逐项按 id 改 order/parentId（store.rs reorder_tasks_inner），不是整表替换。并发改不同条目互不影响；改同一条目后写胜；renormalize 会连带改同级 order。Phase 1 可保留，Phase 2 再改相对操作。

## D. 整表/快照级（5 个，高风险，须限制或改造）
- undo_undo：全局快照回滚 —— 必须按用户反向操作改造（已知悬崖）。
- undo_clear：清全局栈 —— 按用户隔离后自然消失。
- data_import：快照导入（merge/replace）—— 团队工作区应限 Owner，replace 需二次确认。
- backups_restore：整表恢复 —— 同上，限 Owner。
- tasks_cleanup：按保留期批量删已完成 —— 团队工作区应限 Owner 或关闭。

## 结论
整表回写类只有 D 组 5 个，且都有明确处置（改造 1、限权 3、隔离后消失 1）；其余写命令都是字段级。Grok 担心的「整表回写多则 +3–5 天」不成立。Phase 1 工期修正为约 6–9 agent-days（Grok 区间下半段），主要量在账号/工作区/邀请、权限上下文贯穿、个人配置与 AI/MCP 拆分、Undo 改造与前端工作区切换。
