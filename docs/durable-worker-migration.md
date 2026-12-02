# Durable Worker 迁移方案

> 状态：三个阶段全部落地——一、二阶段（2026-10-07，迁移 0026/0027）；
> 第三阶段（2026-12-02，`toon.agent_run` 作业 kind + workflow 租约化认领续跑，
> 迁移 0034）。单副本约束已解除。
> 目标：消除 Gateway 单副本限制（AGENTS.md 中记录的架构约束），使
> Agent/Workflow 运行时可以水平扩展并在进程崩溃后恢复。

## 现状与问题

Gateway 进程内仍持有两类运行时状态：

1. `ACTIVE_RUNS`（`toonflow_agents.rs`）：Agent 运行的 `AbortHandle` 注册表。
   取消/中止依赖同进程句柄；进程重启后运行标记为 interrupted，但无法续跑。
2. ~~`FLOW_DATA_CACHE`（`toonflow_agent_tool_utils.rs`）~~：**已于第一阶段迁入
   `toonflow.agent_flow_cache` 表（0026）**。多副本网关对“数据未变化”的
   判定现在保持一致。

已具备的持久化基础：`toonflow.agent_runs`（状态/输入/输出/重试关联）、
`toonflow.agent_events`（阶段消息）、`toonflow.distributed_jobs`
（NATS JetStream 租约作业，toon-worker 已消费 `toon.video_quality` 等）、
断点续跑恢复指令（对齐方案 P1，2026-10-07）。

## 第二阶段：Agent 运行注册表持久化（已落地，迁移 0027）

- `agent_runs` 新增 `lease_until`/`heartbeat_at`/`cancel_requested`；
  `run_with_tools` 每轮续租 90 秒并感知跨副本取消（置位即返回“用户已中止”）。
- `stop` 先落取消标志（任一副本的运行循环下一轮感知），再走同进程
  abort 即时路径。
- `recover_stale` 改为租约式：仅租约过期且不在本进程活跃集的运行判
  interrupted；其他副本仍在心跳的运行不受影响。重试走既有断点续跑。

- `agent_runs` 增加租约列（`lease_owner`、`lease_until`、`heartbeat_at`），
  运行中的 Agent 定期心跳续租；租约过期的运行由任一网关实例标记
  interrupted，用户重试即走既有断点续跑路径。
- 取消语义：`cancel` 接口从“同进程 abort”改为“写取消标志 + 广播”，
  运行方在工具调用间隙检查标志；同进程时保留即时 abort 作为快速路径。
- SSE 流：`agent_events` 已持久化，流式输出改为事件表尾随读
  （或 NATS subject），任意副本都能承接断开的 WebSocket。

## 第三阶段：执行体迁移到 toon-worker（已落地）

- Agent 的模型调用循环改造为 `distributed_jobs` 的 kind `toon.agent_run`
  （`toonflow_agent_jobs::enqueue_agent_run` 入队，隐藏 `task_class='text'`
  任务行承载；`execute_distributed_agent_run` 在 worker 内无头执行，
  复用 worker 的租约/重试/心跳协议）。作业重试只发生在 worker 崩溃后，
  重投递即按断点续跑指令继续；运行到达任意终态即作业成功。
- Gateway 退化为无状态入口：WS chat/start/retry 只创建运行并入队；
  流式输出由会话侧尾随转发任务（500ms 轮询 `agent_run_events` 重放
  delta/tool 帧）保持原有体验；sync `/agents/chat` 保留进程内执行
  （请求作用域，逐轮续租 + ACTIVE_RUNS 注册）。
- 单轮模型调用期间由 `spawn_lease_heartbeat`（30s）维持租约，跨进程
  不会把长轮误判中断；`recover_stale` 跳过有活跃 `toon.agent_run`
  作业的运行（生命周期归作业机制）。
- Workflow 运行时多副本安全：启动修复收缩为「仅任务行兜底」，workflow
  节点/运行的清理全部走租约化 sweep——孤儿运行按 `resume_count` 上限
  （3 次，0034）CAS 认领并从失败节点重试一次（续跑编排器），video
  节点复用持久化 video_ids 防重复计费；达上限回退人工 `retry_node`。
- 验收（已通过）：`test-distributed-jobs-e2e.sh` 网关被杀后 worker 直接
  驱动 SQL 入队的 Agent 运行到终态；`test-gateway-e2e.sh` 注入崩溃
  fixtures——运行节点租约过期的运行被内联回收认领并重驱动到 success，
  死前收到取消请求的运行按 cancelled 收尾不复活。
