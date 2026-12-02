//! durable-worker 第三阶段：Agent 模型调用循环迁入 toon-worker。
//!
//! Gateway 只创建运行并入队 `toon.agent_run` 分布式作业（NATS JetStream
//! 分发 + PostgreSQL 租约状态机，复用 toon.video_quality 的完整协议），
//! 执行体不再占用网关进程；网关崩溃或重启不影响进行中的运行。

use serde_json::json;

use rust_toon_framework_database::PgPool;

/// distributed_jobs 的 Agent 运行作业类型。
pub const AGENT_RUN_JOB_KIND: &str = "toon.agent_run";

/// 作业重试上限：仅 worker 崩溃（租约过期）会触发重试，每次重试都以
/// 断点续跑指令继续（见 `execute_distributed_agent_run`），上限防毒丸循环。
const AGENT_RUN_MAX_ATTEMPTS: i32 = 3;

/// 创建隐藏任务行并入队 Agent 运行作业。
/// `task_class='text'` 在任务页列表中被过滤隐藏（toonflow_resources 的
/// `task_class<>'text'` 条件），聊天频繁入队不会刷屏任务管理。
/// 幂等：同一运行已有未完成作业时直接复用。
pub async fn enqueue_agent_run(pool: &PgPool, run_id: i64, project_id: i64) -> Result<i64, String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| format!("Agent 运行入队失败：{error}"))?;
    if let Some((job_id,)) = sqlx::query_as::<_, (i64,)>(
        "SELECT id FROM toonflow.distributed_jobs
         WHERE kind=$1 AND payload->>'runId'=$2 AND state IN ('queued','running','retry')
         LIMIT 1",
    )
    .bind(AGENT_RUN_JOB_KIND)
    .bind(run_id.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| format!("Agent 运行入队失败：{error}"))?
    {
        tx.commit()
            .await
            .map_err(|error| format!("Agent 运行入队失败：{error}"))?;
        return Ok(job_id);
    }
    let task_id: i64 = sqlx::query_scalar(
        "INSERT INTO toonflow.tasks
             (project_id,task_class,description,state,start_time,input,progress_total)
         VALUES($1,'text',$2,'running',
                (extract(epoch FROM clock_timestamp())*1000)::bigint,$3,1)
         RETURNING id",
    )
    .bind(project_id)
    .bind(format!("Agent 运行 {run_id}"))
    .bind(json!({"runId": run_id}))
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| format!("Agent 运行入队失败：{error}"))?;
    let job_id: i64 = sqlx::query_scalar(
        "INSERT INTO toonflow.distributed_jobs(task_id,kind,payload,max_attempts)
         VALUES($1,$2,$3,$4) RETURNING id",
    )
    .bind(task_id)
    .bind(AGENT_RUN_JOB_KIND)
    .bind(json!({"runId": run_id}))
    .bind(AGENT_RUN_MAX_ATTEMPTS)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| format!("Agent 运行入队失败：{error}"))?;
    tx.commit()
        .await
        .map_err(|error| format!("Agent 运行入队失败：{error}"))?;
    Ok(job_id)
}

/// 运行到达终态后同步隐藏任务行，保持任务/作业/运行三方状态一致
/// （gateway_repair 以「有活跃作业」保护任务行，终态行不再需要保护）。
pub(crate) async fn finish_agent_run_task(
    pool: &PgPool,
    task_id: i64,
    run_state: &str,
    reason: Option<&str>,
) {
    let state = if run_state == "success" {
        "success"
    } else {
        "failed"
    };
    let _ = sqlx::query(
        "UPDATE toonflow.tasks
         SET state=$2, reason=$3, progress_current=1
         WHERE id=$1",
    )
    .bind(task_id)
    .bind(state)
    .bind(reason)
    .execute(pool)
    .await;
}
