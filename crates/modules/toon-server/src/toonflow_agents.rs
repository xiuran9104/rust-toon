use crate::toonflow_agent_events::record as record_run_event;
use crate::toonflow_episode_renders::{ensure_project_access, ensure_script_in_project};
use crate::{
    ToonState, ai_client,
    shared::require,
    toonflow_agent_jobs, toonflow_agent_runtime,
    toonflow_agent_tools::{self, RunLease},
    toonflow_ws::WsEmitter,
};
use axum::{Json, extract::State};
use rust_toon_framework_common::ApiResponse;
use rust_toon_framework_security::{CurrentUser, SecurityConfig, TokenService};
use rust_toon_framework_web::AppError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::FromRow;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;
use tracing::{info, warn};

static ACTIVE_RUNS: LazyLock<Mutex<HashMap<i64, tokio::task::AbortHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 把按 token 到达的流式 delta 合并为约一个时间窗口一行的写入量。
/// durable 路径与 WS 路径共用：`push` 在窗口到期时返回应落库的块，
/// 流结束后用 `take_tail` 取走未跨窗口的尾部。Clone 共享同一缓冲，
/// 流式回调与流结束后的调用方各持一份即可。
#[derive(Clone)]
pub(crate) struct DeltaBatcher {
    state: std::sync::Arc<Mutex<DeltaBatchState>>,
    interval: std::time::Duration,
}

struct DeltaBatchState {
    buffer: String,
    last_flush: std::time::Instant,
}

impl DeltaBatcher {
    pub(crate) fn new(interval: std::time::Duration) -> Self {
        Self {
            state: std::sync::Arc::new(Mutex::new(DeltaBatchState {
                buffer: String::new(),
                last_flush: std::time::Instant::now(),
            })),
            interval,
        }
    }

    /// 追加 delta；窗口到期时返回合并后的待写入块（调用方立刻持久化）。
    pub(crate) fn push(&self, delta: &str) -> Option<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.buffer.push_str(delta);
        if state.last_flush.elapsed() < self.interval {
            return None;
        }
        state.last_flush = std::time::Instant::now();
        Some(std::mem::take(&mut state.buffer))
    }

    /// 取走尾部残余；为空返回 None。回放不能被截断，流结束必须调用。
    pub(crate) fn take_tail(&self) -> Option<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!state.buffer.is_empty()).then(|| std::mem::take(&mut state.buffer))
    }
}

/// 守卫式取消：仅当运行仍处于 running 时置为 canceled。返回是否生效。
pub(crate) async fn mark_run_canceled(
    pool: &sqlx::PgPool,
    run_id: i64,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("UPDATE toonflow.agent_runs SET state='canceled',error_reason=$2,finish_time=$3 WHERE id=$1 AND state='running'")
            .bind(run_id)
            .bind(reason)
            .bind(now_ms())
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// 查询某隔离键当前是否有 running 运行；重连时用于 emit run:active。
pub(crate) async fn latest_running_run(
    pool: &sqlx::PgPool,
    agent_type: &str,
    isolation_key: &str,
) -> Result<Option<(i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id,start_time FROM toonflow.agent_runs WHERE agent_type=$1 AND isolation_key=$2 AND state='running' ORDER BY start_time DESC LIMIT 1",
    )
    .bind(agent_type)
    .bind(isolation_key)
    .fetch_optional(pool)
    .await
}

/// 运行以错误收尾时的终态：用户主动中止（含停止后运行循环在下一轮
/// 发现“运行已结束”）归为 canceled，其余为 failed。
fn terminal_state_for_error(error: &str) -> &'static str {
    if error.contains("用户已中止") || error.contains("运行已结束") {
        "canceled"
    } else {
        "failed"
    }
}

/// durable 运行每轮的租约续期 + 跨会话取消感知。HTTP 路径与 WS 路径共用：
/// `Err(原因)` 表示应当立即中止本轮运行（其他会话已 stop 或运行已结束）。
pub(crate) async fn renew_lease_and_check_cancel(
    pool: &sqlx::PgPool,
    run_id: i64,
) -> Result<(), String> {
    let row: Option<(bool,)> = sqlx::query_as(
        "UPDATE toonflow.agent_runs
         SET lease_until=now()+interval '90 seconds',heartbeat_at=$2
         WHERE id=$1 AND state='running'
         RETURNING cancel_requested",
    )
    .bind(run_id)
    .bind(now_ms())
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    match row {
        Some((true,)) => Err("用户已中止".into()),
        Some(_) => Ok(()),
        None => Err("运行已结束".into()),
    }
}

type ProjectContextRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    Option<i64>,
    String,
    String,
);
type RetryRunRow = (String, String, i64, Option<i64>, String, bool, i32);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRequest {
    pub agent_type: String,
    pub isolation_key: String,
    pub project_id: i64,
    pub script_id: Option<i64>,
    pub content: String,
    #[serde(default)]
    pub think: bool,
    #[serde(default)]
    pub think_level: i32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRequest {
    agent_type: String,
    isolation_key: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMemoryRequest {
    agent_type: String,
    project_id: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearMemoryRequest {
    agent_type: String,
    isolation_key: String,
    memory_type: Option<String>,
}
#[derive(Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRow {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub memory_type: String,
    pub create_time: i64,
}
#[derive(Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RunRow {
    id: i64,
    agent_type: String,
    isolation_key: String,
    project_id: i64,
    script_id: Option<i64>,
    input: String,
    output: Option<String>,
    state: String,
    error_reason: Option<String>,
    think: bool,
    think_level: i32,
    start_time: i64,
    finish_time: Option<i64>,
    retry_of_id: Option<i64>,
}

#[derive(Deserialize)]
pub struct RunIdRequest {
    id: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRequest {
    run_id: i64,
    #[serde(default)]
    after_id: i64,
}
#[derive(Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    id: i64,
    run_id: i64,
    event_type: String,
    data: Value,
    create_time: i64,
}

fn validate_agent(value: &str) -> Result<&'static str, AppError> {
    match value {
        "scriptAgent" => Ok("scriptAgent:decisionAgent"),
        "productionAgent" => Ok("productionAgent:decisionAgent"),
        _ => Err(AppError::bad_request(
            "agentType 仅支持 scriptAgent 或 productionAgent",
        )),
    }
}

fn session_scope(agent_type: &str, isolation_key: &str) -> Result<(i64, Option<i64>), AppError> {
    validate_agent(agent_type)?;
    let parts = isolation_key.split(':').collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) || parts[0] != agent_type {
        return Err(AppError::bad_request("invalid agent isolation key"));
    }
    let parse_id = |text: &str| {
        text.parse::<i64>()
            .ok()
            .filter(|id| *id > 0 && id.to_string() == text)
            .ok_or_else(|| AppError::bad_request("invalid agent scope id"))
    };
    let project_id = parse_id(parts[1])?;
    let script_id = match parts.get(2).copied() {
        None => None,
        Some("project") if agent_type == "scriptAgent" => None,
        Some("none") if agent_type == "productionAgent" => None,
        Some(value) if agent_type == "productionAgent" => Some(parse_id(value)?),
        _ => return Err(AppError::bad_request("invalid agent isolation key")),
    };
    Ok((project_id, script_id))
}

pub(crate) async fn authorize_session(
    state: &ToonState,
    user: &CurrentUser,
    agent_type: &str,
    isolation_key: &str,
) -> Result<(i64, Option<i64>), AppError> {
    let (project_id, script_id) = session_scope(agent_type, isolation_key)?;
    ensure_project_access(&state.pool, user, project_id).await?;
    if let Some(script_id) = script_id {
        ensure_script_in_project(&state.pool, project_id, script_id).await?;
    }
    Ok((project_id, script_id))
}

pub(crate) async fn authorize_context(
    state: &ToonState,
    user: &CurrentUser,
    agent_type: &str,
    isolation_key: &str,
    project_id: i64,
    script_id: Option<i64>,
) -> Result<(), AppError> {
    let scope = session_scope(agent_type, isolation_key)?;
    if scope.0 != project_id || (agent_type == "productionAgent" && scope.1 != script_id) {
        return Err(AppError::bad_request(
            "agent context does not match isolation key",
        ));
    }
    authorize_session(state, user, agent_type, isolation_key).await?;
    if let Some(script_id) = script_id {
        ensure_script_in_project(&state.pool, project_id, script_id).await?;
    }
    Ok(())
}

async fn authorize_run(state: &ToonState, user: &CurrentUser, run_id: i64) -> Result<(), AppError> {
    let (project_id, script_id): (i64, Option<i64>) =
        sqlx::query_as("SELECT project_id,script_id FROM toonflow.agent_runs WHERE id=$1")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AppError::internal("failed to authorize agent run"))?
            .ok_or_else(|| AppError::not_found("agent run not found"))?;
    ensure_project_access(&state.pool, user, project_id).await?;
    if let Some(script_id) = script_id {
        ensure_script_in_project(&state.pool, project_id, script_id).await?;
    }
    Ok(())
}

/// Public version used by the WebSocket handler.
pub fn agent_key_for(agent_type: &str) -> Result<&'static str, String> {
    match agent_type {
        "scriptAgent" => Ok("scriptAgent:decisionAgent"),
        "productionAgent" => Ok("productionAgent:decisionAgent"),
        _ => Err("agentType 仅支持 scriptAgent 或 productionAgent".into()),
    }
}

fn format_chapter_ranges(indexes: &[i32]) -> String {
    let Some((&first, rest)) = indexes.split_first() else {
        return "无".to_string();
    };
    let mut ranges = Vec::new();
    let mut start = first;
    let mut end = first;
    for &index in rest {
        if index == end + 1 {
            end = index;
        } else {
            ranges.push(if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            });
            start = index;
            end = index;
        }
    }
    ranges.push(if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    });
    ranges.join("、")
}

async fn project_context(state: &ToonState, request: &ChatRequest) -> Result<String, AppError> {
    let project: Option<ProjectContextRow> = sqlx::query_as("SELECT name,project_type,type,intro,art_style,video_ratio,image_model,video_model,mode,director_manual FROM toonflow.projects WHERE id=$1")
        .bind(request.project_id).fetch_optional(&state.pool).await.map_err(|_| AppError::internal("failed to load agent project"))?;
    let (
        name,
        project_template,
        kind,
        intro,
        style,
        ratio,
        image_model,
        video_model,
        mode,
        director_manual,
    ) = project.ok_or_else(|| AppError::not_found("project not found"))?;
    let image_rules = crate::toonflow_asset_prompt::ImageRules::load(&state.pool).await;
    let world_context = crate::toonflow_asset_prompt::project_world_context(
        &project_template,
        &kind,
        &intro,
        &image_rules,
    );
    if request.agent_type == "scriptAgent" {
        let chapters: Vec<(i32, bool)> = sqlx::query_as(
            "SELECT chapter_index,event_state=1 AND COALESCE(event,'')<>''
             FROM toonflow.novels WHERE project_id=$1 ORDER BY chapter_index",
        )
        .bind(request.project_id)
        .fetch_all(&state.pool)
        .await
        .map_err(|_| AppError::internal("failed to load agent chapter catalog"))?;
        let imported_range = match (chapters.first(), chapters.last()) {
            (Some((first, _)), Some((last, _))) => format!("第{first}-{last}章"),
            _ => "无".to_string(),
        };
        let extracted = chapters
            .iter()
            .filter_map(|(index, ready)| ready.then_some(*index))
            .collect::<Vec<_>>();
        let extracted_ranges = format_chapter_ranges(&extracted);
        Ok(format!(
            "## 项目信息\n小说名称：{name}\n项目模板：{project_template}\n小说类型：{kind}\n小说简介：{intro}\n视觉风格：{style}\n视频画幅：{ratio}\n世界观上下文：{world_context}\n导入章节：{}章（{imported_range}）\n已完成事件提取：{}章\n可用于改编的原著章节：{extracted_ranges}\n\n**重要**：平台规格=视频画幅({ratio})，风格定位=小说类型({kind})+视觉风格({style})。这两项参数已由项目配置确定，无需再向用户确认，直接使用即可。推荐或确认改编范围时，必须明确写出起止章节，并以“可用于改编的原著章节”为依据；尚未完成事件提取的章节必须先提示用户提取事件，不得直接进入生成。",
            chapters.len(),
            extracted.len(),
        ))
    } else {
        let image_model_label = if let Some(id) = image_model {
            sqlx::query_as::<_, (String, Value)>(
                "SELECT name,config FROM ai.model_configs WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AppError::internal("failed to load image model"))?
            .map(|(name, config)| {
                format!(
                    "{name}（ID {id}，多参：{}）",
                    if config
                        .get("multiReference")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        "是"
                    } else {
                        "否"
                    }
                )
            })
            .unwrap_or_else(|| format!("未知模型（ID {id}）"))
        } else {
            "未配置".into()
        };
        let video_model_label = if let Some(id) = video_model {
            sqlx::query_as::<_, (String, Value)>(
                "SELECT name,config FROM ai.model_configs WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AppError::internal("failed to load video model"))?
            .map(|(name, config)| {
                format!(
                    "{name}（ID {id}，多参：{}）",
                    if config
                        .get("multiReference")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        "是"
                    } else {
                        "否"
                    }
                )
            })
            .unwrap_or_else(|| format!("未知模型（ID {id}）"))
        } else {
            "未配置".into()
        };
        let script = if let Some(id) = request.script_id {
            sqlx::query_as::<_, (String, String)>(
                "SELECT name,content FROM toonflow.scripts WHERE id=$1 AND project_id=$2",
            )
            .bind(id)
            .bind(request.project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AppError::internal("failed to load agent script"))?
        } else {
            None
        };
        if request.script_id.is_some() && script.is_none() {
            return Err(AppError::bad_request("当前剧本不存在或不属于当前项目"));
        }
        let script_context = script
            .map(|(n, c)| format!("\n当前剧本：{n}\n剧本内容：{c}"))
            .unwrap_or_default();
        let world_priority = crate::toonflow_prompt_store::load(
            &state.pool,
            "productionWorldPriority",
            PRODUCTION_WORLD_PRIORITY,
        )
        .await;
        Ok(format!(
            "## 生产上下文\n项目：{name}\n项目模板：{project_template}\n项目题材：{kind}\n项目描述：{intro}\n世界观上下文：{world_context}\n视觉风格：{style}\n导演手册：{director_manual}\n图像模型：{}\n视频模型：{}\n视频画幅：{ratio}\n视频生成模式：{mode}\n分镜面板写入模式：{}{script_context}\n\n{world_priority}",
            image_model_label,
            video_model_label,
            if mode == "text" {
                "纯文本多参模式"
            } else {
                "首位帧模式"
            }
        ))
    }
}

/// Use the same current project/script/model context for every production stage,
/// including repair passes and automatic supervision.
pub(crate) async fn production_context(
    state: &ToonState,
    project_id: i64,
    script_id: Option<i64>,
) -> Result<String, AppError> {
    project_context(
        state,
        &ChatRequest {
            agent_type: "productionAgent".into(),
            isolation_key: String::new(),
            project_id,
            script_id,
            content: String::new(),
            think: false,
            think_level: 0,
        },
    )
    .await
}

async fn memory_context(state: &ToonState, request: &ChatRequest) -> Result<String, AppError> {
    let summary_limit =
        toonflow_agent_runtime::setting_usize(&state.pool, "summaryLimit", 5).await as i64;
    let short_term_limit =
        toonflow_agent_runtime::setting_usize(&state.pool, "shortTermLimit", 8).await as i64;
    let rag_limit = toonflow_agent_runtime::setting_usize(&state.pool, "ragLimit", 5).await;
    let summaries:Vec<String>=sqlx::query_scalar("SELECT content FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='summary' ORDER BY create_time DESC LIMIT $3").bind(&request.agent_type).bind(&request.isolation_key).bind(summary_limit).fetch_all(&state.pool).await.map_err(|_|AppError::internal("failed to load agent memory"))?;
    let messages:Vec<(String,String)>=sqlx::query_as("SELECT role,content FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='message' AND summarized=false ORDER BY create_time DESC LIMIT $3").bind(&request.agent_type).bind(&request.isolation_key).bind(short_term_limit).fetch_all(&state.pool).await.map_err(|_|AppError::internal("failed to load agent memory"))?;
    let recent = messages
        .into_iter()
        .rev()
        .map(|(r, c)| format!("{r}: {c}"))
        .collect::<Vec<_>>()
        .join("\n");
    let relevant = toonflow_agent_runtime::relevant_memories(
        &state.pool,
        &request.agent_type,
        &request.isolation_key,
        &request.content,
        rag_limit,
    )
    .await
    .map_err(|_| AppError::internal("failed to retrieve relevant agent memory"))?;
    // The memory block is the editable `agentMemoryContext` prompt row.
    let template = crate::toonflow_prompt_store::load(
        &state.pool,
        "agentMemoryContext",
        MEMORY_CONTEXT,
    )
    .await;
    Ok(template
        .replace("{relevant}", &relevant.join("\n"))
        .replace(
            "{summaries}",
            &summaries.into_iter().rev().collect::<Vec<_>>().join("\n"),
        )
        .replace("{recent}", &recent))
}

pub(crate) async fn add_memory(
    state: &ToonState,
    agent: &str,
    isolation: &str,
    role: &str,
    content: &str,
    project_id: i64,
) -> Result<i64, AppError> {
    let id: i64 = sqlx::query_scalar("INSERT INTO toonflow.agent_memories(agent_type,isolation_key,role,content,create_time) VALUES($1,$2,$3,$4,$5) RETURNING id").bind(agent).bind(isolation).bind(role).bind(content).bind(now_ms()).fetch_one(&state.pool).await.map_err(|_|AppError::internal("failed to save agent memory"))?;
    toonflow_agent_runtime::store_memory_embedding(&state.pool, id, content).await;
    summarize_if_needed(state, agent, isolation, project_id).await;
    Ok(id)
}

/// Layout of the memory block. The editable copy is the `agentMemoryContext`
/// row of the prompt table.
pub(crate) const MEMORY_CONTEXT: &str = "## Memory\n以下是内部记忆，不要主动说明记忆机制。\n相关记忆：\n{relevant}\n历史摘要：\n{summaries}\n近期对话：\n{recent}";

/// Instruction for compressing finished exchanges into a summary. The
/// editable copy is the `agentMemorySummary` row of the prompt table.
pub(crate) const MEMORY_SUMMARY: &str = "将对话压缩为{max}字以内的事实摘要，只输出摘要。";

async fn summarize_if_needed(
    state: &ToonState,
    agent_type: &str,
    isolation_key: &str,
    project_id: i64,
) {
    let messages_per_summary =
        toonflow_agent_runtime::setting_usize(&state.pool, "messagesPerSummary", 6).await;
    let summary_max_length =
        toonflow_agent_runtime::setting_usize(&state.pool, "summaryMaxLength", 500).await;
    let rows:Vec<(i64,String,String)>=sqlx::query_as("SELECT id,role,content FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='message' AND summarized=false ORDER BY create_time LIMIT $3").bind(agent_type).bind(isolation_key).bind(messages_per_summary as i64).fetch_all(&state.pool).await.unwrap_or_default();
    if rows.len() < messages_per_summary {
        return;
    }
    let source = rows
        .iter()
        .map(|(_, r, c)| format!("{r}: {c}"))
        .collect::<Vec<_>>()
        .join("\n");
    let instruction = crate::toonflow_prompt_store::load(
        &state.pool,
        "agentMemorySummary",
        MEMORY_SUMMARY,
    )
    .await
    .replace("{max}", &summary_max_length.to_string());
    // Like every other agent call, the model is the project's chat model.
    let Ok(summary) = ai_client::project_text(
        &state.pool,
        "universalAi",
        project_id,
        &instruction,
        &source,
    )
    .await
    else {
        return;
    };
    let ids = rows.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
    let Ok(mut tx) = state.pool.begin().await else {
        return;
    };
    let Ok(summary_id) = sqlx::query_scalar("INSERT INTO toonflow.agent_memories(agent_type,isolation_key,role,content,memory_type,related_message_ids,create_time) VALUES($1,$2,'system',$3,'summary',$4,$5) RETURNING id").bind(agent_type).bind(isolation_key).bind(&summary).bind(json!(ids)).bind(now_ms()).fetch_one(&mut *tx).await else {return};
    let _ = sqlx::query("UPDATE toonflow.agent_memories SET summarized=true WHERE id=ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await;
    if tx.commit().await.is_ok() {
        toonflow_agent_runtime::store_memory_embedding(&state.pool, summary_id, &summary).await;
    }
}

/// Tool overview for the native tool-calling loops. It only names tools and
/// their key arguments; the authoritative parameter shape is the tool schema.
fn tool_catalog(agent_type: &str) -> &'static str {
    if agent_type == "scriptAgent" {
        "## 工具一览\n章节与读取：get_novel_events({chapterIndexs})、get_novel_text({chapterIndex})、get_script_content({ids})、get_planData({key})。\n派发：run_sub_agent_storySkeleton({prompt})、run_sub_agent_adaptationStrategy({prompt})、run_sub_agent_script({prompt})、run_supervision_agent({prompt})。\n保存：save_scripts()。不传参数：把剧本子 Agent 已生成的工作区断点全部写入项目（推荐，正文不经模型转写）；也可传 scripts:[{name,content}]。全部集数完成后必须调用它，未保存不得宣称完成。\n技能与记忆：use_skill({path})、read_skill_file({path})、deepRetrieve({keyword})。deepRetrieve 只检索历史对话记忆，不读取实时工作区数据。\n参数以工具定义为准。"
    } else {
        "## 工具一览\n派发：run_sub_agent_director_plan({prompt})、run_sub_agent_derive_assets({prompt})、run_sub_agent_generate_assets({prompt})、run_sub_agent_storyboard_table({prompt})、run_sub_agent_storyboard_panel({prompt})、run_sub_agent_storyboard_gen({prompt})、run_sub_agent_image_edit({prompt})、run_sub_agent_supervision({prompt})。\n工作区：get_flowData({key})、set_flowData({key,value})、add_deriveAsset({assetsId,appearanceId,id,name,desc})、del_deriveAsset({assetsId,id})、generate_deriveAsset({ids,concurrentCount})、add_flowData_storyboard({videoDesc,sceneKey,sceneStateKey,sceneStateParentKey,sceneStateDescription,track,duration,prompt,associateAssetsIds,shouldGenerateImage})、update_storyboard({id,...})、generate_storyboard({ids,concurrentCount})、delete_storyboard({ids})。\n视频工作台：get_video_workbench({})、generate_video_prompt({trackId})、update_video_prompt({trackId,prompt})、select_video({trackId,videoId})。\n技能与记忆：use_skill({path})、read_skill_file({path})、deepRetrieve({keyword})。deepRetrieve 只检索当前项目与当前剧本的生产对话记忆，不读取实时工作区数据。\n参数以工具定义为准。"
    }
}

/// Text-tag protocol, used only by the streaming fallback for models whose
/// platform cannot call tools natively.
fn tool_call_protocol() -> &'static str {
    r#"当前通道不支持原生工具调用。需要调用工具时，仅输出一个或多个如下标签，不要编造结果：
<tool_call>{"name":"工具名","arguments":{}}</tool_call>"#
}

/// Some models answer a native tool request with `<tool_call>` text tags in
/// the message content instead of `tool_calls`. Promote complete, valid tags
/// so the run keeps working rather than returning raw protocol text.
fn promote_embedded_tool_calls(message: &mut Value) -> bool {
    let has_native_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if has_native_calls {
        return false;
    }
    let Some(text) = message.get("content").and_then(Value::as_str) else {
        return false;
    };
    let calls = parse_tool_calls(text);
    if calls.is_empty() {
        return false;
    }
    let promoted = calls
        .into_iter()
        .map(|(name, arguments)| {
            json!({
                "id": format!("call_{}", uuid::Uuid::new_v4().simple()),
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            })
        })
        .collect::<Vec<_>>();
    let Some(object) = message.as_object_mut() else {
        return false;
    };
    object.insert("tool_calls".into(), Value::Array(promoted));
    object.insert("content".into(), Value::Null);
    true
}

fn thinking_instruction(enabled: bool, level: i32) -> &'static str {
    if !enabled {
        return "直接处理任务，不展示内部推理过程。";
    }
    match level.clamp(0, 3) {
        0 => "进行简短检查后作答，不展示内部推理过程。",
        1 => "进行基础分析和约束检查，不展示内部推理过程。",
        2 => "进行较深入的多步分析、工具规划和结果复核，不展示内部推理过程。",
        _ => "进行完整的多方案分析、工具规划、交叉检查和最终复核，不展示内部推理过程。",
    }
}

/// Execution discipline shared by the production sub-agents. The editable copy
/// is the `productionExecutorRules` row of the prompt table.
pub(crate) const PRODUCTION_EXECUTOR_RULES: &str = "\n\n## 生产执行约束\n1. 剧本是只读输入，不重新生成。项目描述和当前剧本决定世界观与时代事实，画风和导演手册只提供审美及镜头技法；古今混合题材必须逐元素保留各自年代。\n2. 基础人物禁止直接进入分镜：分镜只能引用人物衍生形象，同一造型跨场复用，禁止重复生成；瞬时表情、动作和局部特写留在分镜描述中。\n3. 衍生图片和分镜图属于付费生成，只处理用户确认的范围。重试前先读取任务与媒体状态，只重试失败或缺失项，不得为已完成内容重复付费生成。\n4. 每阶段必须读取实时工作区并以实际保存结果为完成依据。已有内容在原版本上修改，禁止只用文字声称写入或生成完成。";

/// Priority of project facts over style and manuals, closing the production
/// context of every production agent. The editable copy is the
/// `productionWorldPriority` row of the prompt table.
pub(crate) const PRODUCTION_WORLD_PRIORITY: &str = "世界观优先级：用户当前明确修改 > 当前剧本、项目描述与已确认资产事实 > 选定画风和导演技法 > 通用默认值。画风只控制表现技法与审美，不得替换项目描述和剧本中明确的时代、人物、地点或道具。专业手册不得覆盖项目事实或用户明确修改。";

/// Decision-layer pipeline rules. The decision skill carries them; this text
/// is appended only while the stored skill lacks the marker.
pub(crate) fn decision_rule(agent_type: &str) -> toonflow_agent_runtime::SkillRule {
    let text = if agent_type == "scriptAgent" {
        "\n\n## 流水线铁律\n1. 阶段必须串行：故事骨架 → 改编策略 → 剧本编写，禁止跳过或合并\n2. 阶段1故事骨架、阶段2改编策略完成后必须分别调用 run_supervision_agent 审核，并把审核报告展示给用户\n3. 用户确认阶段1/2审核结果后才能进入下一阶段\n4. 阶段3不调用监督层：必须按集序为每一集单独调用 run_sub_agent_script，每次只生成一集；每集完成后服务端自动存入工作区断点，全部集数完成后调用一次 save_scripts（不传参数）把断点入库，决策层不转写正文，未保存不得宣称完成。已完成的集数（返回结果或工作区断点中已有）视为断点存档，禁止整集重新生成\n5. 用户给出明确原著章节范围但未指定集数或单集时长时，必须先调用 get_novel_events 读取该范围，依据各章核心事件的数量与情节完整性，主动给出明确的推荐集数、单集时长及简短理由，再等待用户确认；禁止仅显示“待确认”或继续把同一问题原样抛给用户\n6. 项目参数未全部确认前，不得调用任何生成或保存工具"
    } else {
        "\n\n## 生产流水线铁律\n1. 默认顺序：导演规划 → 按需人物造型衍生分析 → 用户确认后生成所需衍生图片 → 分镜表（保存后自动复审）→ 分镜面板 → 按需生成分镜图。剧本是只读输入，不重新生成。\n2. 基础人物禁止直接进入分镜：分镜只能引用人物衍生形象，同一造型跨场复用，禁止重复生成；瞬时表情、动作和局部特写留在分镜描述中。\n3. 衍生图片属于付费生成，只处理用户确认的资产；图片未就绪只阻挡依赖它的步骤（分镜图、视频），不阻挡导演规划和分镜表。\n4. 项目描述和当前剧本决定世界观与时代事实；画风和导演手册只提供审美及镜头技法。古今混合题材必须逐元素保留各自年代。\n5. 每阶段必须读取实时工作区并以实际保存结果为完成依据。已有内容在原版本上修改，禁止只用文字声称写入或生成完成。\n6. 重试前先读取任务与媒体状态，只重试失败或缺失项，不得为已完成内容重复付费生成。\n7. 分镜表保存后工具会基于最新版本自动复审并返回评分，同一轮不再重复调用监制；用户修改内容后旧审核结论失效。\n8. 视频生成、配音和成片导出不在 Agent 流程内，引导用户前往视频工作台。"
    };
    toonflow_agent_runtime::SkillRule {
        marker: "<!-- toonflow-rules:pipeline -->",
        text,
    }
}

fn stop_run_after_tool_failure(tool_name: &str) -> bool {
    tool_name.starts_with("run_sub_agent_") || tool_name == "run_supervision_agent"
}

fn parse_tool_calls(text: &str) -> Vec<(String, Value)> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<tool_call>") {
        let content = &rest[start + 11..];
        let Some(end) = content.find("</tool_call>") else {
            break;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&content[..end])
            && let Some(name) = value.get("name").and_then(Value::as_str)
        {
            calls.push((
                name.to_string(),
                value.get("arguments").cloned().unwrap_or_else(|| json!({})),
            ));
        }
        rest = &content[end + 12..];
    }
    calls
}

fn parse_native_tool_arguments(arguments: &str) -> Result<Value, &'static str> {
    serde_json::from_str(arguments).map_err(|_| "工具参数不是合法 JSON，请修正参数后重新调用")
}

fn tool_names(agent_type: &str) -> &'static [&'static str] {
    if agent_type == "scriptAgent" {
        &[
            "get_novel_events",
            "get_novel_text",
            "get_script_content",
            "get_planData",
            "run_sub_agent_storySkeleton",
            "run_sub_agent_adaptationStrategy",
            "run_sub_agent_script",
            "run_supervision_agent",
            "save_scripts",
            "use_skill",
            "read_skill_file",
            "deepRetrieve",
        ]
    } else {
        &[
            "get_flowData",
            "set_flowData",
            "add_deriveAsset",
            "del_deriveAsset",
            "generate_deriveAsset",
            "add_flowData_storyboard",
            "update_storyboard",
            "generate_storyboard",
            "delete_storyboard",
            "get_video_workbench",
            "generate_video_prompt",
            "update_video_prompt",
            "select_video",
            "run_sub_agent_derive_assets",
            "run_sub_agent_generate_assets",
            "run_sub_agent_director_plan",
            "run_sub_agent_storyboard_gen",
            "run_sub_agent_image_edit",
            "run_sub_agent_storyboard_panel",
            "run_sub_agent_storyboard_table",
            "run_sub_agent_supervision",
            "use_skill",
            "read_skill_file",
            "deepRetrieve",
        ]
    }
}

fn tool_def(name: &str) -> Value {
    match name {
        "get_novel_events" => {
            json!({"type":"function","function":{"name":"get_novel_events","description":"获取项目中的章节事件列表。返回章节号、标题和已提取的事件数据。校验章节范围或读取事件时使用。","parameters":{"type":"object","properties":{"chapterIndexs":{"type":"array","items":{"type":"integer"},"description":"需要查询的章节编号数组"}},"required":["chapterIndexs"]}}})
        }
        "get_novel_text" => {
            json!({"type":"function","function":{"name":"get_novel_text","description":"获取指定章节的原始小说文本内容。需要读取原文细节时使用。","parameters":{"type":"object","properties":{"chapterIndex":{"type":"integer","description":"章节编号"}},"required":["chapterIndex"]}}})
        }
        "get_script_content" => {
            json!({"type":"function","function":{"name":"get_script_content","description":"读取已有剧本内容。用于执行层子Agent读取已生成的剧本。","parameters":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"},"description":"剧本ID数组"}},"required":["ids"]}}})
        }
        "get_planData" => {
            json!({"type":"function","function":{"name":"get_planData","description":"读取当前项目的故事骨架、改编策略和已保存剧本工作区数据。","parameters":{"type":"object","properties":{"key":{"type":"string","description":"固定为 scriptAgent"}},"required":["key"]}}})
        }
        "run_sub_agent_storySkeleton" => {
            json!({"type":"function","function":{"name":"run_sub_agent_storySkeleton","description":"派发任务给「编剧」执行层子Agent，进行故事骨架搭建（阶段1）。项目参数确认且章节校验通过后调用。仅需传入prompt参数。完成后必须调用run_supervision_agent审核。","parameters":{"type":"object","properties":{"prompt":{"type":"string","description":"派发给子Agent的执行指令（正文≤100字），需在头部附带【项目配置】"}},"required":["prompt"]}}})
        }
        "run_sub_agent_adaptationStrategy" => {
            json!({"type":"function","function":{"name":"run_sub_agent_adaptationStrategy","description":"派发任务给「编剧」执行层子Agent，进行改编策略制定（阶段2）。阶段1审核通过后调用。仅需传入prompt参数。完成后必须调用run_supervision_agent审核。","parameters":{"type":"object","properties":{"prompt":{"type":"string","description":"派发给子Agent的执行指令（正文≤100字），需在头部附带【项目配置】"}},"required":["prompt"]}}})
        }
        "run_sub_agent_script" => {
            json!({"type":"function","function":{"name":"run_sub_agent_script","description":"【阶段3】派发剧本编写任务给「编剧」执行层子Agent。每次调用只生成一集剧本。必须按集序逐集调用；每集完成后服务端自动存入工作区断点，全部集数完成后调用一次save_scripts（不传参数）入库。仅需传入prompt参数。","parameters":{"type":"object","properties":{"prompt":{"type":"string","description":"派发给子Agent的执行指令（正文≤100字），需指定当前第几集和总集数（如：请编写第1/3集剧本）"}},"required":["prompt"]}}})
        }
        "run_supervision_agent" => {
            json!({"type":"function","function":{"name":"run_supervision_agent","description":"派发审核任务给「编辑」监督层子Agent。阶段1和阶段2的子Agent正常完成后必须立即调用，不可跳过。审核返回A/B/C/D评分，决策层必须展示报告并等待用户回复后才继续。","parameters":{"type":"object","properties":{"prompt":{"type":"string","description":"审核指令，指定审核对象和维度"}},"required":["prompt"]}}})
        }
        "save_scripts" => {
            json!({"type":"function","function":{"name":"save_scripts","description":"将生成的剧本写入项目数据库。不传参数：直接保存剧本子Agent已完成的工作区断点（推荐，正文不会被改写）；传入scripts时按给定列表保存。全部集数完成后必须调用此工具，未保存不得宣称完成。","parameters":{"type":"object","properties":{"scripts":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string","description":"剧本名称"},"content":{"type":"string","description":"剧本完整内容"}},"required":["name","content"]},"description":"剧本数组；不传则保存工作区断点中的全部剧本"}}}}})
        }
        "deepRetrieve" => {
            json!({"type":"function","function":{"name":"deepRetrieve","description":"搜索历史对话和记忆中的相关信息（项目进度、历史产出摘要、审核记录）。是否主动调用以当前 Agent 的技能指令为准；不用于读取实时工作区数据。","parameters":{"type":"object","properties":{"keyword":{"type":"string","description":"搜索关键词"}},"required":["keyword"]}}})
        }
        "use_skill" => {
            json!({"type":"function","function":{"name":"use_skill","description":"加载动态Skill内容。需要专项技法参考时使用，传入skill文件路径即可获取完整内容。","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Skill文件路径（含 .md），如 production_skills/storyboard_prompt_techniques.md"}},"required":["path"]}}})
        }
        "read_skill_file" => {
            json!({"type":"function","function":{"name":"read_skill_file","description":"读取已列出的动态 Skill 资源文件。","parameters":{"type":"object","properties":{"path":{"type":"string","description":"skill_list 中的安全相对路径"}},"required":["path"]}}})
        }
        // Production agent tools
        "get_flowData" => {
            json!({"type":"function","function":{"name":"get_flowData","description":"读取生产工作区数据。可读取剧本、导演规划、资产列表、分镜表、分镜面板等。","parameters":{"type":"object","properties":{"key":{"type":"string","description":"数据key: script/scriptPlan/assets/storyboardTable/storyboard"}},"required":["key"]}}})
        }
        "set_flowData" => {
            json!({"type":"function","function":{"name":"set_flowData","description":"写入生产工作区数据。scriptPlan/storyboardTable 传 Markdown 字符串，其余数据也可传对象或数组。","parameters":{"type":"object","properties":{"key":{"type":"string","description":"数据key"},"value":{"type":["string","object","array","null"],"description":"要写入的数据；导演规划应直接传 Markdown 字符串"}},"required":["key","value"]}}})
        }
        "add_deriveAsset" => {
            json!({"type":"function","function":{"name":"add_deriveAsset","description":"根据资产提取阶段保存的人物造型新增或更新衍生人物资产。","parameters":{"type":"object","properties":{"assetsId":{"type":"integer"},"appearanceId":{"type":"integer","description":"get_flowData 返回的 appearance.id"},"id":{"type":["integer","null"]},"name":{"type":"string"},"desc":{"type":"string"}},"required":["assetsId","appearanceId","name","desc"]}}})
        }
        "del_deriveAsset" => {
            json!({"type":"function","function":{"name":"del_deriveAsset","description":"删除衍生资产。","parameters":{"type":"object","properties":{"assetsId":{"type":"integer"},"id":{"type":"integer"}},"required":["assetsId","id"]}}})
        }
        "generate_deriveAsset" => {
            json!({"type":"function","function":{"name":"generate_deriveAsset","description":"生成人物衍生图片并等待整批任务完成，返回实际媒体状态；失败时返回原因。传入已获用户授权的资产ID，可设置并发数。","parameters":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}},"concurrentCount":{"type":"integer"}},"required":["ids"]}}})
        }
        "add_flowData_storyboard" => {
            json!({"type":"function","function":{"name":"add_flowData_storyboard","description":"向分镜面板新增一条分镜记录。首位帧 prompt 中每个角色 @图N 必须作为主语独立写明基础姿态和承托物，不能只作为他人视线或动作的宾语；没有明确转换动作时逐镜展开上一镜姿态。sceneKey 必须取分镜表当前场标题并规范为 scN；sceneStateKey 表示同场景内的累计物理状态，初始为 base，门/桌损坏后改用稳定的新状态键。","parameters":{"type":"object","properties":{"videoDesc":{"type":"string"},"prompt":{"type":["string","null"]},"sceneKey":{"type":"string","pattern":"^sc[1-9][0-9]*$"},"sceneStateKey":{"type":"string","pattern":"^[a-z][a-z0-9_-]{0,63}$"},"sceneStateParentKey":{"type":["string","null"],"description":"当前状态的前置状态键；base 必须为 null"},"sceneStateDescription":{"type":"string","description":"当前状态相对前态的可见变化；base 应说明初始状态，同一状态各镜必须一致"},"track":{"type":"string"},"duration":{"type":"integer"},"associateAssetsIds":{"type":["array","null"],"items":{"type":"integer"}},"shouldGenerateImage":{"type":["boolean","string"],"description":"是否生成本镜分镜图：首位帧模式传 true，纯文本多参模式传 false"}},"required":["videoDesc","sceneKey","sceneStateKey","sceneStateParentKey","sceneStateDescription","track","duration"]}}})
        }
        "update_storyboard" => {
            json!({"type":"function","function":{"name":"update_storyboard","description":"更新已有分镜记录的字段、场景状态或当前画面真实可见的资产。提示词中 @图N 必须与 associateAssetsIds 顺序一一对应；每个角色 @图N 必须作为主语独立写明基础姿态和承托物，不能只作为他人视线或动作的宾语。","parameters":{"type":"object","properties":{"id":{"type":"integer"},"videoDesc":{"type":"string"},"prompt":{"type":"string"},"sceneKey":{"type":"string","pattern":"^sc[1-9][0-9]*$"},"sceneStateKey":{"type":"string","pattern":"^[a-z][a-z0-9_-]{0,63}$"},"sceneStateParentKey":{"type":["string","null"]},"sceneStateDescription":{"type":"string"},"track":{"type":"string"},"duration":{"type":"integer"},"associateAssetsIds":{"type":"array","items":{"type":"integer"}},"shouldGenerateImage":{"type":"boolean"}},"required":["id"]}}})
        }
        "generate_storyboard" => {
            json!({"type":"function","function":{"name":"generate_storyboard","description":"触发分镜图片生成（异步任务）。传入分镜ID数组。","parameters":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}},"concurrentCount":{"type":"integer"}},"required":["ids"]}}})
        }
        "delete_storyboard" => {
            json!({"type":"function","function":{"name":"delete_storyboard","description":"批量删除分镜记录。","parameters":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}}},"required":["ids"]}}})
        }
        "get_video_workbench" => {
            json!({"type":"function","function":{"name":"get_video_workbench","description":"读取当前剧本的视频工作台、视频轨道、提示词、生成状态和候选视频。","parameters":{"type":"object","properties":{}}}})
        }
        "generate_video_prompt" => {
            json!({"type":"function","function":{"name":"generate_video_prompt","description":"为指定视频轨道生成视频提示词。","parameters":{"type":"object","properties":{"trackId":{"type":"integer"}},"required":["trackId"]}}})
        }
        "update_video_prompt" => {
            json!({"type":"function","function":{"name":"update_video_prompt","description":"更新指定视频轨道的视频提示词。","parameters":{"type":"object","properties":{"trackId":{"type":"integer"},"prompt":{"type":"string"}},"required":["trackId","prompt"]}}})
        }
        "select_video" => {
            json!({"type":"function","function":{"name":"select_video","description":"从指定轨道的成功候选视频中确认选用一个视频。","parameters":{"type":"object","properties":{"trackId":{"type":"integer"},"videoId":{"type":"integer"}},"required":["trackId","videoId"]}}})
        }
        "run_sub_agent_derive_assets" => {
            json!({"type":"function","function":{"name":"run_sub_agent_derive_assets","description":"【阶段2】派发人物造型衍生分析任务给执行层子Agent：逐个出场人物核对造型并写入衍生资产。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_generate_assets" => {
            json!({"type":"function","function":{"name":"run_sub_agent_generate_assets","description":"【阶段3】派发人物衍生图片生成任务给执行层子Agent。传入已获用户确认的范围；工具会等待整批图片结束并返回实际媒体状态。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_director_plan" => {
            json!({"type":"function","function":{"name":"run_sub_agent_director_plan","description":"【阶段1】派发导演规划任务给执行层「执行导演」子Agent。分析剧本、拆分场次、输出拍摄计划。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_storyboard_gen" => {
            json!({"type":"function","function":{"name":"run_sub_agent_storyboard_gen","description":"【阶段6】派发分镜图生成任务给执行层子Agent。只提交指令指定的分镜 ID，不会扩大为全部分镜。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_image_edit" => {
            json!({"type":"function","function":{"name":"run_sub_agent_image_edit","description":"派发图片编辑指令规划任务给执行层子Agent：为图片流节点生成一条可直接使用的中文编辑指令，不生成图片。prompt 只需写明目标类型，如「为 targetType=storyboard 的图片编辑节点生成编辑指令」（storyboard/role/costume/scene/tool）。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_storyboard_panel" => {
            json!({"type":"function","function":{"name":"run_sub_agent_storyboard_panel","description":"【阶段5】派发分镜面板写入任务给执行层子Agent。将分镜表逐条写入面板。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_storyboard_table" => {
            json!({"type":"function","function":{"name":"run_sub_agent_storyboard_table","description":"【阶段4】派发分镜表构建或修复任务给执行层子Agent。成功写入后会自动复审并在同一结果中返回基于最新版本的 A/B/C/D 评分；同一轮无需再次调用监制。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        "run_sub_agent_supervision" => {
            json!({"type":"function","function":{"name":"run_sub_agent_supervision","description":"【审核】派发审核任务给监督层「监制」子Agent。对分镜表进行质量审核。","parameters":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}})
        }
        _ => {
            json!({"type":"function","function":{"name":name,"description":format!("Toonflow Agent 工具: {name}"),"parameters":{"type":"object","properties":{},"additionalProperties":true}}})
        }
    }
}

fn native_tool_definitions(agent_type: &str) -> Vec<Value> {
    tool_names(agent_type)
        .iter()
        .map(|name| tool_def(name))
        .collect()
}

#[cfg(test)]
pub(crate) async fn run_scoped_production_agent(
    state: &ToonState,
    agent_key: &str,
    system: &str,
    prompt: &str,
    project_id: i64,
    script_id: Option<i64>,
    allowed_tools: &[&str],
) -> Result<String, AppError> {
    run_scoped_production_agent_with_emitter(
        state,
        agent_key,
        system,
        prompt,
        project_id,
        script_id,
        allowed_tools,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_scoped_production_agent_with_emitter(
    state: &ToonState,
    agent_key: &str,
    system: &str,
    prompt: &str,
    project_id: i64,
    script_id: Option<i64>,
    allowed_tools: &[&str],
    emitter: Option<&WsEmitter>,
    lease: Option<crate::toonflow_agent_tools::RunLease>,
) -> Result<String, AppError> {
    let stage_message = emitter.map(|emitter| {
        let name = match agent_key.rsplit(':').next().unwrap_or(agent_key) {
            "deriveAssetsAgent" => "衍生分析",
            "generateAssetsAgent" => "衍生生成",
            "directorPlanAgent" => "导演规划",
            "storyboardTableAgent" => "分镜表",
            "storyboardPanelAgent" => "分镜面板",
            "storyboardGenAgent" => "分镜图",
            "imageEditAgent" => "图片编辑规划",
            "supervisionAgent" => "监制审核",
            _ => "生产执行",
        };
        let (message_id, _) = emitter.new_message(name, "assistant");
        let content_id = emitter.add_content(&message_id, "text", &json!("阶段执行中…\n"));
        (message_id, content_id, emitter.clone())
    });
    let result = run_scoped_production_agent_inner(
        state,
        agent_key,
        system,
        prompt,
        project_id,
        script_id,
        allowed_tools,
        lease,
    )
    .await;
    if let Some((message_id, content_id, emitter)) = stage_message {
        match &result {
            Ok(output) => {
                emitter.text_delta(&message_id, &content_id, output);
                emitter.text_complete(&message_id, &content_id);
                emitter.update_message(&message_id, "complete", None);
            }
            Err(error) => {
                emitter.update_message(&message_id, "error", Some(&format!("{error:?}")));
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_scoped_production_agent_inner(
    state: &ToonState,
    agent_key: &str,
    system: &str,
    prompt: &str,
    project_id: i64,
    script_id: Option<i64>,
    allowed_tools: &[&str],
    lease: Option<crate::toonflow_agent_tools::RunLease>,
) -> Result<String, AppError> {
    let allowed_tools = scoped_production_tools(allowed_tools);
    let definitions = allowed_tools
        .iter()
        .map(|name| tool_def(name))
        .collect::<Vec<_>>();
    let skills = toonflow_agent_runtime::available_skills(&state.pool, agent_key, project_id)
        .await
        .map_err(AppError::bad_request)?;
    let skill_guide = skills
        .iter()
        .map(|(path, name, description)| format!("- {name}（{description}）：{path}"))
        .collect::<Vec<_>>()
        .join("\n");
    // Execution discipline is an editable prompt row. The world-priority
    // rule already closes the project context inside `system`.
    let executor_rules = crate::toonflow_prompt_store::load(
        &state.pool,
        "productionExecutorRules",
        PRODUCTION_EXECUTOR_RULES,
    )
    .await;
    let mut messages = vec![
        json!({"role":"system","content":format!(
            "{system}\n\n当前阶段仅允许这些工具：{}。写入权限以此列表为准。\n\n当前阶段可用 Skill：\n{skill_guide}\n按需调用 use_skill 读取完整内容。{executor_rules}",
            allowed_tools.join(", ")
        )}),
        json!({"role":"user","content":prompt}),
    ];
    for _ in 0..24 {
        // 取消检查点：工作流节点任务在此续租并感知取消（这些节点任务
        // 一次可达数分钟，不能只靠外层轮次边界）。
        if let Some(lease) = &lease {
            lease
                .check(&state.pool)
                .await
                .map_err(AppError::bad_request)?;
        }
        let raw = ai_client::project_text_tools(
            &state.pool,
            agent_key,
            project_id,
            messages.clone(),
            definitions.clone(),
        )
        .await
        .map_err(AppError::bad_request)?;
        let message = raw
            .pointer("/choices/0/message")
            .cloned()
            .ok_or_else(|| AppError::bad_request("执行层 Agent 响应缺少 message"))?;
        let calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if calls.is_empty() {
            return Ok(message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string());
        }
        messages.push(message);
        for call in calls {
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("执行层工具调用缺少 id"))?;
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::bad_request("执行层工具调用缺少名称"))?;
            if !allowed_tools.contains(&name) {
                return Err(AppError::bad_request(format!(
                    "执行层 Agent 请求了未授权工具 {name}"
                )));
            }
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let arguments = match parse_native_tool_arguments(arguments) {
                Ok(arguments) => arguments,
                Err(message) => {
                    messages.push(json!({
                        "role":"tool",
                        "tool_call_id":call_id,
                        "content":json!({"error":message}).to_string()
                    }));
                    continue;
                }
            };
            let request = toonflow_agent_tools::ToolRequest {
                emitter: None,
                lease: lease.clone(),
                agent_type: "productionAgent".to_string(),
                agent_key: Some(agent_key.to_string()),
                isolation_key: String::new(),
                project_id,
                script_id,
                tool_name: name.to_string(),
                arguments,
            };
            let result = Box::pin(toonflow_agent_tools::execute_recorded(state, &request)).await;
            let content = match result {
                Ok((_, value)) => value.to_string(),
                Err(error) => json!({"error":format!("{error:?}")}).to_string(),
            };
            messages.push(json!({"role":"tool","tool_call_id":call_id,"content":content}));
        }
    }
    Err(AppError::bad_request("执行层 Agent 工具调用超过最大轮数"))
}

fn scoped_production_tools<'a>(allowed: &[&'a str]) -> Vec<&'a str> {
    let mut tools = allowed.to_vec();
    for name in ["use_skill", "read_skill_file"] {
        if !tools.contains(&name) {
            tools.push(name);
        }
    }
    tools
}

async fn run_native_tools(
    state: &ToonState,
    request: &ChatRequest,
    agent_key: &str,
    system: &str,
    run_id: i64,
) -> Result<String, String> {
    let mut messages = vec![
        json!({"role":"system","content":system}),
        json!({"role":"user","content":request.content}),
    ];
    for _ in 0..12 {
        // durable 第二/三阶段：进程内同步路径同样逐轮续租并感知取消；
        // 单轮模型调用期间由心跳任务维持租约，防止长请求被误判中断。
        renew_lease_and_check_cancel(&state.pool, run_id).await?;
        let heartbeat = spawn_lease_heartbeat(&state.pool, run_id);
        let raw = ai_client::project_text_tools(
            &state.pool,
            agent_key,
            request.project_id,
            messages.clone(),
            native_tool_definitions(&request.agent_type),
        )
        .await;
        heartbeat.abort();
        let raw = raw?;
        let mut message = raw
            .pointer("/choices/0/message")
            .cloned()
            .ok_or_else(|| "模型工具响应缺少 message".to_string())?;
        promote_embedded_tool_calls(&mut message);
        let calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if calls.is_empty() {
            let output = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if output.is_empty() {
                return Err("模型工具响应缺少文本".into());
            }
            sqlx::query("INSERT INTO toonflow.agent_run_events(run_id,event_type,data,create_time)VALUES($1,'delta',$2,$3)")
                .bind(run_id)
                .bind(json!({"text":output}))
                .bind(now_ms())
                .execute(&state.pool)
                .await
                .map_err(|error| error.to_string())?;
            return Ok(output);
        }
        messages.push(message);
        for call in calls {
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "tool_call 缺少 id".to_string())?;
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(|| "tool_call 缺少名称".to_string())?;
            if !tool_names(&request.agent_type).contains(&name) {
                return Err(format!("模型请求了未授权工具 {name}"));
            }
            record_run_event(
                &state.pool,
                run_id,
                "tool_call",
                json!({"tool": name, "mode": "native"}),
            )
            .await;
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            // A malformed argument payload is handed back so the model can
            // correct it, instead of failing the whole run.
            let arguments: Value = match serde_json::from_str(arguments) {
                Ok(arguments) => arguments,
                Err(_) => {
                    let error = "工具参数不是合法 JSON，请修正参数后重新调用";
                    record_run_event(
                        &state.pool,
                        run_id,
                        "tool_result",
                        json!({"tool": name, "success": false, "error": error}),
                    )
                    .await;
                    messages.push(
                        json!({"role":"tool","tool_call_id":call_id,"content":json!({"error":error}).to_string(),"success":false}),
                    );
                    continue;
                }
            };
            let tool_request = toonflow_agent_tools::ToolRequest {
                emitter: None,
                lease: Some(RunLease::AgentRun(run_id)),
                agent_type: request.agent_type.clone(),
                agent_key: Some(agent_key.to_string()),
                isolation_key: request.isolation_key.clone(),
                project_id: request.project_id,
                script_id: request.script_id,
                tool_name: name.to_string(),
                arguments,
            };
            let (output, success) =
                match toonflow_agent_tools::execute_recorded(state, &tool_request).await {
                    Ok((call_id, value)) => {
                        record_run_event(
                            &state.pool,
                            run_id,
                            "tool_result",
                            json!({"callId": call_id, "tool": name, "success": true}),
                        )
                        .await;
                        (value, true)
                    }
                    Err(error) => {
                        let error = format!("{error:?}");
                        record_run_event(
                            &state.pool,
                            run_id,
                            "tool_result",
                            json!({"tool": name, "success": false, "error": error}),
                        )
                        .await;
                        if stop_run_after_tool_failure(name) {
                            return Err(format!("{name} 执行失败：{error}"));
                        }
                        (json!({"error":error}), false)
                    }
                };
            messages
                .push(json!({"role":"tool","tool_call_id":call_id,"content":output.to_string(),"success":success}));
        }
    }
    Err("Agent 工具调用超过最大轮数".into())
}

async fn run_with_tools(
    state: &ToonState,
    request: &ChatRequest,
    agent_key: &str,
    system: &str,
    run_id: i64,
) -> Result<String, String> {
    let primary_skill = toonflow_agent_runtime::load_agent_skill(&state.pool, agent_key).await?;
    let available_skills =
        toonflow_agent_runtime::available_skills(&state.pool, agent_key, request.project_id)
            .await?;
    let skill_guide = if available_skills.is_empty() {
        String::new()
    } else {
        format!(
            "\n可用 Skill（仅在需要时调用 use_skill 加载完整内容）：{}。加载 Skill 后可调用 read_skill_file 读取其资源文件。",
            available_skills
                .iter()
                .map(|(path, name, description)| format!("{name}（{description}）={path}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    // The decision skill carries its pipeline rules; the built-in text is
    // appended only while the stored skill does not.
    let rule = decision_rule(&request.agent_type);
    let complete_system = format!(
        "{primary_skill}\n\n{system}\n\n{}{}\n{}{}",
        tool_catalog(&request.agent_type),
        skill_guide,
        thinking_instruction(request.think, request.think_level),
        toonflow_agent_runtime::missing_rules(&primary_skill, std::slice::from_ref(&rule))
    );
    match run_native_tools(state, request, agent_key, &complete_system, run_id).await {
        Ok(output) => return Ok(output),
        Err(error) if !error.contains("暂不支持工具调用") => return Err(error),
        Err(_) => {}
    }
    // Only the text-tag fallback for platforms without native tool calling
    // gets the `<tool_call>` protocol; the native loops never see it.
    let fallback_system = format!("{complete_system}\n\n{}", tool_call_protocol());
    let mut prompt = request.content.clone();
    for attempt in 0..4 {
        // durable 第二阶段：每轮续租 90 秒并感知跨副本取消；任一副本
        // stop 都会置 cancel_requested，租约过期由 recover_stale 判中断。
        renew_lease_and_check_cancel(&state.pool, run_id).await?;
        if attempt > 0 {
            record_run_event(
                &state.pool,
                run_id,
                "retry",
                json!({"attempt": attempt + 1, "message": "Agent 正在根据工具结果重试生成"}),
            )
            .await;
        }
        // Durable deltas arrive per token; coalesce them so a long generation
        // writes one row per ~200ms instead of one row per token.
        let batcher = DeltaBatcher::new(std::time::Duration::from_millis(200));
        let callback_batcher = batcher.clone();
        let event_pool = state.pool.clone();
        let output = ai_client::project_text_stream(
            &state.pool,
            agent_key,
            request.project_id,
            &fallback_system,
            &prompt,
            move |delta: String| {
                let chunk = callback_batcher.push(&delta);
                let pool = event_pool.clone();
                async move {
                    let Some(chunk) = chunk else {
                        return Ok(());
                    };
                    sqlx::query("INSERT INTO toonflow.agent_run_events(run_id,event_type,data,create_time)VALUES($1,'delta',$2,$3)").bind(run_id).bind(json!({"text":chunk})).bind(now_ms()).execute(&pool).await.map_err(|error|error.to_string())?;
                    Ok(())
                }
            },
        )
        .await?;
        // The stream tail never crossed the flush window; persist it too so
        // replay never truncates the final text.
        if let Some(tail) = batcher.take_tail() {
            sqlx::query("INSERT INTO toonflow.agent_run_events(run_id,event_type,data,create_time)VALUES($1,'delta',$2,$3)").bind(run_id).bind(json!({"text":tail})).bind(now_ms()).execute(&state.pool).await.map_err(|error|error.to_string())?;
        }
        let calls = parse_tool_calls(&output);
        if calls.is_empty() {
            return Ok(output);
        }
        let mut results = Vec::new();
        for (name, arguments) in calls {
            record_run_event(&state.pool, run_id, "tool_call", json!({"tool": name})).await;
            let tool_request = toonflow_agent_tools::ToolRequest {
                emitter: None,
                lease: Some(RunLease::AgentRun(run_id)),
                agent_type: request.agent_type.clone(),
                agent_key: Some(agent_key.to_string()),
                isolation_key: request.isolation_key.clone(),
                project_id: request.project_id,
                script_id: request.script_id,
                tool_name: name.clone(),
                arguments,
            };
            match toonflow_agent_tools::execute_recorded(state, &tool_request).await {
                Ok((call_id, value)) => {
                    record_run_event(
                        &state.pool,
                        run_id,
                        "tool_result",
                        json!({"callId": call_id, "tool": name, "success": true}),
                    )
                    .await;
                    results
                        .push(json!({"callId":call_id,"tool":name,"success":true,"result":value}))
                }
                Err(error) => {
                    let error = format!("{error:?}");
                    record_run_event(
                        &state.pool,
                        run_id,
                        "tool_result",
                        json!({"tool": name, "success": false, "error": error}),
                    )
                    .await;
                    if stop_run_after_tool_failure(&name) {
                        return Err(format!("{name} 执行失败：{error}"));
                    }
                    results.push(json!({"tool":name,"success":false,"error":error}))
                }
            }
        }
        prompt = format!(
            "用户任务：{}\n工具执行结果：{}\n请根据结果继续；如无需其他工具，直接给出最终答复。",
            request.content,
            serde_json::to_string_pretty(&results).unwrap_or_default()
        );
    }
    Err("Agent 工具调用超过最大轮数".to_string())
}

pub(crate) async fn create_run(state: &ToonState, request: &ChatRequest) -> Result<i64, AppError> {
    validate_agent(&request.agent_type)?;
    if request.isolation_key.trim().is_empty() || request.content.trim().is_empty() {
        return Err(AppError::bad_request("isolationKey 和 content 不能为空"));
    }
    let run_id: i64 = sqlx::query_scalar("INSERT INTO toonflow.agent_runs(agent_type,isolation_key,project_id,script_id,input,state,think,think_level,start_time,lease_until,heartbeat_at) VALUES($1,$2,$3,$4,$5,'running',$6,$7,$8,now()+interval '90 seconds',$9) RETURNING id").bind(&request.agent_type).bind(&request.isolation_key).bind(request.project_id).bind(request.script_id).bind(&request.content).bind(request.think).bind(request.think_level.clamp(0,3)).bind(now_ms()).bind(now_ms()).fetch_one(&state.pool).await.map_err(|_|AppError::internal("failed to start agent run"))?;
    Ok(run_id)
}

async fn perform_run(
    state: &ToonState,
    request: &ChatRequest,
    run_id: i64,
) -> Result<String, String> {
    let agent_key = validate_agent(&request.agent_type).map_err(|error| format!("{error:?}"))?;
    record_run_event(
        &state.pool,
        run_id,
        "started",
        json!({"message": "Agent 已启动，正在读取项目上下文"}),
    )
    .await;
    add_memory(
        state,
        &request.agent_type,
        &request.isolation_key,
        "user",
        &request.content,
        request.project_id,
    )
    .await
    .map_err(|error| format!("{error:?}"))?;
    let context = project_context(state, request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let memory = memory_context(state, request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    record_run_event(
        &state.pool,
        run_id,
        "memory_retrieval",
        json!({"message": "已完成 Agent 记忆检索与项目上下文加载"}),
    )
    .await;
    let system = format!("{context}\n{memory}");
    match run_with_tools(state, request, agent_key, &system, run_id).await {
        Ok(output) => {
            add_memory(
                state,
                &request.agent_type,
                &request.isolation_key,
                "assistant",
                &toonflow_agent_runtime::strip_xml_tags(&output),
                request.project_id,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
            sqlx::query("UPDATE toonflow.agent_runs SET output=$2,state='success',finish_time=$3 WHERE id=$1 AND state='running'").bind(run_id).bind(&output).bind(now_ms()).execute(&state.pool).await.map_err(|error|error.to_string())?;
            record_run_event(
                &state.pool,
                run_id,
                "completed",
                json!({"message": "Agent 已完成"}),
            )
            .await;
            Ok(output)
        }
        Err(error) => {
            sqlx::query("UPDATE toonflow.agent_runs SET state='failed',error_reason=$2,finish_time=$3 WHERE id=$1 AND state='running'").bind(run_id).bind(&error).bind(now_ms()).execute(&state.pool).await.ok();
            record_run_event(
                &state.pool,
                run_id,
                "failed",
                json!({"message": "Agent 执行失败", "error": error}),
            )
            .await;
            Err(error)
        }
    }
}

/// WS 运行的推送目标：流式输出写进哪条消息的哪个文本块，以及记到哪次运行。
#[derive(Clone)]
pub(crate) struct LiveRunTarget {
    pub(crate) msg_id: String,
    pub(crate) text_cid: String,
    pub(crate) run_id: i64,
}

/// Run the agent with a WebSocket emitter for real-time streaming.
/// Uses the proven run_with_tools() logic and visualizes the output.
/// durable 第三阶段：WS 运行与 HTTP 运行同级持久化——事件写
/// agent_run_events，每轮续租并感知 cancel_requested，结束时回写
/// agent_runs 终态与 output；断连后任务照常跑完并落库。
pub(crate) async fn run_with_emitter(
    state: &ToonState,
    request: &ChatRequest,
    agent_key: &str,
    emitter: &WsEmitter,
    target: &LiveRunTarget,
    mut abort_rx: watch::Receiver<bool>,
) -> Result<String, String> {
    let run_id = target.run_id;
    record_run_event(
        &state.pool,
        run_id,
        "started",
        json!({"message": "Agent 已启动，正在读取项目上下文"}),
    )
    .await;
    let result =
        run_with_emitter_inner(state, request, agent_key, emitter, target, &mut abort_rx).await;
    match &result {
        Ok(output) => {
            // 记账失败不影响已流式送达的成功结果。
            if let Err(error) = sqlx::query("UPDATE toonflow.agent_runs SET output=$2,state='success',finish_time=$3 WHERE id=$1 AND state='running'")
                .bind(run_id)
                .bind(output)
                .bind(now_ms())
                .execute(&state.pool)
                .await
            {
                warn!(%error, run_id, "failed to finalize agent run state");
            }
            record_run_event(
                &state.pool,
                run_id,
                "completed",
                json!({"message": "Agent 已完成"}),
            )
            .await;
        }
        Err(error) => {
            let final_state = terminal_state_for_error(error);
            if let Err(update_error) = sqlx::query("UPDATE toonflow.agent_runs SET state=$2,error_reason=$3,finish_time=$4 WHERE id=$1 AND state='running'")
                .bind(run_id)
                .bind(final_state)
                .bind(error)
                .bind(now_ms())
                .execute(&state.pool)
                .await
            {
                warn!(%update_error, run_id, "failed to finalize agent run state");
            }
            record_run_event(
                &state.pool,
                run_id,
                "failed",
                json!({"message": "Agent 执行失败", "error": error}),
            )
            .await;
        }
    }
    result
}

async fn run_with_emitter_inner(
    state: &ToonState,
    request: &ChatRequest,
    agent_key: &str,
    emitter: &WsEmitter,
    target: &LiveRunTarget,
    abort_rx: &mut watch::Receiver<bool>,
) -> Result<String, String> {
    let msg_id = target.msg_id.as_str();
    let text_cid = target.text_cid.as_str();
    let run_id = target.run_id;
    // Add user memory
    let _ = add_memory(
        state,
        &request.agent_type,
        &request.isolation_key,
        "user",
        &request.content,
        request.project_id,
    )
    .await;

    let context = project_context(state, request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let memory = memory_context(state, request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let primary_skill = toonflow_agent_runtime::load_agent_skill(&state.pool, agent_key).await?;
    let available_skills =
        toonflow_agent_runtime::available_skills(&state.pool, agent_key, request.project_id)
            .await?;

    let skill_guide = if available_skills.is_empty() {
        String::new()
    } else {
        format!(
            "\n可用 Skill（仅在需要时调用 use_skill 加载完整内容）：{}。加载 Skill 后可调用 read_skill_file 读取其资源文件。",
            available_skills
                .iter()
                .map(|(path, name, description)| format!("{name}（{description}）={path}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    let rule = decision_rule(&request.agent_type);
    let pipeline_rule =
        toonflow_agent_runtime::missing_rules(&primary_skill, std::slice::from_ref(&rule));
    let system = format!(
        "{primary_skill}\n\n{context}\n{memory}\n{}{}\n{}{pipeline_rule}",
        tool_catalog(&request.agent_type),
        skill_guide,
        thinking_instruction(request.think, request.think_level),
    );

    // Try native tools first (handles multi-turn tool calls properly)
    let mut messages = vec![
        json!({"role":"system","content":system}),
        json!({"role":"user","content":request.content}),
    ];

    for round in 0..12 {
        if *abort_rx.borrow_and_update() {
            return Err("用户已中止".into());
        }
        // durable 第三阶段：每轮续租并感知跨会话取消；其他会话 stop
        // 置 cancel_requested 后，本轮结束即中止。
        // durable 第三阶段：每轮续租并感知跨会话取消；其他会话 stop
        // 置 cancel_requested 后，本轮结束即中止。
        renew_lease_and_check_cancel(&state.pool, run_id).await?;

        // WS 增量照常推送；同时按窗口合并落库一份，供重连后的
        // 事件查看与审计回放。
        let batcher = DeltaBatcher::new(std::time::Duration::from_millis(200));
        let callback_batcher = batcher.clone();
        let stream_emitter = emitter.clone();
        let stream_message = msg_id.to_string();
        let stream_content = text_cid.to_string();
        let event_pool = state.pool.clone();
        // 单轮流式调用可能超过 90 秒租约：期间由心跳任务维持租约。
        let heartbeat = spawn_lease_heartbeat(&state.pool, run_id);
        let raw = ai_client::project_text_tools_stream(
            &state.pool,
            agent_key,
            request.project_id,
            messages.clone(),
            native_tool_definitions(&request.agent_type),
            move |delta| {
                let emitter = stream_emitter.clone();
                let message = stream_message.clone();
                let content = stream_content.clone();
                let batcher = callback_batcher.clone();
                let pool = event_pool.clone();
                async move {
                    if let Some(text) = delta.get("content").and_then(Value::as_str) {
                        emitter.text_delta(&message, &content, text);
                        if let Some(chunk) = batcher.push(text) {
                            sqlx::query("INSERT INTO toonflow.agent_run_events(run_id,event_type,data,create_time)VALUES($1,'delta',$2,$3)")
                                .bind(run_id)
                                .bind(json!({"text":chunk}))
                                .bind(now_ms())
                                .execute(&pool)
                                .await
                                .ok();
                        }
                    }
                    Ok(())
                }
            },
        )
        .await;
        heartbeat.abort();
        let raw = raw?;
        if let Some(tail) = batcher.take_tail() {
            sqlx::query("INSERT INTO toonflow.agent_run_events(run_id,event_type,data,create_time)VALUES($1,'delta',$2,$3)")
                .bind(run_id)
                .bind(json!({"text":tail}))
                .bind(now_ms())
                .execute(&state.pool)
                .await
                .ok();
        }

        let mut message = raw
            .pointer("/choices/0/message")
            .cloned()
            .ok_or_else(|| "模型工具响应缺少 message".to_string())?;
        promote_embedded_tool_calls(&mut message);

        let calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if calls.is_empty() {
            let text = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if text.is_empty() {
                // Model might have hit context limit or returned refusal
                // Continue loop to retry with shorter context
                warn!("模型返回空内容，跳过本轮（第{}轮）", round);
                continue;
            }

            let _ = add_memory(
                state,
                &request.agent_type,
                &request.isolation_key,
                "assistant",
                &toonflow_agent_runtime::strip_xml_tags(&text),
                request.project_id,
            )
            .await;
            return Ok(text);
        }

        // Process tool calls
        messages.push(message);
        for call in &calls {
            let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let arguments: Value = serde_json::from_str(arguments).unwrap_or(json!({}));

            // Visualize tool call
            let tool_call_id = uuid::Uuid::new_v4().to_string();
            let args_str = serde_json::to_string_pretty(&arguments).unwrap_or_default();
            let tc_cid = emitter.tool_call_start(msg_id, &tool_call_id, name);
            emitter.tool_call_args(msg_id, &tc_cid, &tool_call_id, &args_str);

            if !tool_names(&request.agent_type).contains(&name) {
                let err = format!("模型请求了未授权工具 {name}");
                emitter.tool_call_error(msg_id, &tc_cid, &tool_call_id, &err);
                return Err(err);
            }

            record_run_event(
                &state.pool,
                run_id,
                "tool_call",
                json!({"tool": name, "mode": "native"}),
            )
            .await;

            let tool_request = toonflow_agent_tools::ToolRequest {
                lease: Some(RunLease::AgentRun(target.run_id)),
                agent_type: request.agent_type.clone(),
                agent_key: Some(agent_key.to_string()),
                isolation_key: request.isolation_key.clone(),
                project_id: request.project_id,
                script_id: request.script_id,
                tool_name: name.to_string(),
                arguments,
                emitter: Some(emitter.clone()),
            };

            match toonflow_agent_tools::execute_recorded(state, &tool_request).await {
                Ok((record_id, value)) => {
                    let result_str = serde_json::to_string_pretty(&value).unwrap_or_default();
                    emitter.tool_call_success(msg_id, &tc_cid, &tool_call_id, &result_str);
                    record_run_event(
                        &state.pool,
                        run_id,
                        "tool_result",
                        json!({"callId": record_id, "tool": name, "success": true}),
                    )
                    .await;
                    messages.push(
                        json!({"role":"tool","tool_call_id":call_id,"content":value.to_string()}),
                    );
                }
                Err(error) => {
                    let err_str = format!("{error:?}");
                    emitter.tool_call_error(msg_id, &tc_cid, &tool_call_id, &err_str);
                    record_run_event(
                        &state.pool,
                        run_id,
                        "tool_result",
                        json!({"tool": name, "success": false, "error": err_str}),
                    )
                    .await;
                    if stop_run_after_tool_failure(name) {
                        return Err(format!("{name} 执行失败：{err_str}"));
                    }
                    messages.push(json!({"role":"tool","tool_call_id":call_id,"content":err_str}));
                }
            }
        }
    }

    Err("Agent 工具调用超过最大轮数".into())
}

pub async fn chat(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<ChatRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    require(&user, "toon:project:update")?;
    recover_stale(&state).await;
    let run_id = create_run(&state, &request).await?;
    // 进程内同步执行（请求作用域）。注册活跃集防止本进程周期 sweep
    // 把超过一个租约周期的长请求误判为中断。
    let task_state = state.clone();
    let handle = tokio::spawn(async move {
        let result = perform_run(&task_state, &request, run_id).await;
        ACTIVE_RUNS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&run_id);
        result
    });
    ACTIVE_RUNS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(run_id, handle.abort_handle());
    let output = handle
        .await
        .map_err(|_| AppError::internal("agent run task aborted"))?
        .map_err(AppError::bad_request)?;
    Ok(Json(ApiResponse::new(
        json!({"id":run_id,"state":"success","content":output}),
    )))
}

pub async fn start(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<ChatRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    require(&user, "toon:project:update")?;
    authorize_context(
        &state,
        &user,
        &request.agent_type,
        &request.isolation_key,
        request.project_id,
        request.script_id,
    )
    .await?;
    recover_stale(&state).await;
    let run_id = create_run(&state, &request).await?;
    // durable 第三阶段：执行体迁入 toon-worker——网关只创建运行并入队，
    // 崩溃/重启网关不再影响进行中的运行（作业重投递即断点续跑）。
    toonflow_agent_jobs::enqueue_agent_run(&state.pool, run_id, request.project_id)
        .await
        .map_err(AppError::bad_request)?;
    Ok(Json(ApiResponse::new(
        json!({"id":run_id,"state":"running"}),
    )))
}

pub async fn run_state(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<RunIdRequest>,
) -> Result<Json<ApiResponse<RunRow>>, AppError> {
    require(&user, "toon:project:read")?;
    authorize_run(&state, &user, request.id).await?;
    let row=sqlx::query_as("SELECT id,agent_type,isolation_key,project_id,script_id,input,output,state,error_reason,think,think_level,start_time,finish_time,retry_of_id FROM toonflow.agent_runs WHERE id=$1").bind(request.id).fetch_optional(&state.pool).await.map_err(|_|AppError::internal("failed to get agent run"))?.ok_or_else(||AppError::not_found("agent run not found"))?;
    Ok(Json(ApiResponse::new(row)))
}

pub async fn stop(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<RunIdRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    require(&user, "toon:project:update")?;
    authorize_run(&state, &user, request.id).await?;
    // durable 第二阶段：先落取消标志，跨副本运行中的循环会在下一轮感知；
    // 同进程句柄保留为即时中止的快速路径。
    let _ = sqlx::query(
        "UPDATE toonflow.agent_runs SET cancel_requested=true WHERE id=$1 AND state='running'",
    )
    .bind(request.id)
    .execute(&state.pool)
    .await;
    if let Some(handle) = ACTIVE_RUNS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&request.id)
    {
        handle.abort();
    }
    let result=sqlx::query("UPDATE toonflow.agent_runs SET state='canceled',error_reason='用户已中止',finish_time=$2 WHERE id=$1 AND state='running'").bind(request.id).bind(now_ms()).execute(&state.pool).await.map_err(|_|AppError::internal("failed to stop agent run"))?;
    if result.rows_affected() == 0 {
        return Err(AppError::bad_request("运行已结束或不存在"));
    }
    Ok(Json(ApiResponse::new(
        json!({"id":request.id,"state":"canceled"}),
    )))
}

pub async fn events(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<EventRequest>,
) -> Result<Json<ApiResponse<Vec<RunEvent>>>, AppError> {
    require(&user, "toon:project:read")?;
    authorize_run(&state, &user, request.run_id).await?;
    let rows=sqlx::query_as("SELECT id,run_id,event_type,data,create_time FROM toonflow.agent_run_events WHERE run_id=$1 AND id>$2 ORDER BY id LIMIT 500").bind(request.run_id).bind(request.after_id).fetch_all(&state.pool).await.map_err(|_|AppError::internal("failed to get agent events"))?;
    Ok(Json(ApiResponse::new(rows)))
}

/// 单轮模型调用期间的租约心跳：每 30 秒续租一次，轮结束即 abort。
/// 没有它，超过 90 秒的单轮调用会被其它进程的 recover_stale 误判中断
/// （durable 第三阶段执行体不再与本进程 ACTIVE_RUNS 同生命周期）。
pub(crate) fn spawn_lease_heartbeat(pool: &sqlx::PgPool, run_id: i64) -> tokio::task::AbortHandle {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let _ = sqlx::query(
                "UPDATE toonflow.agent_runs
                 SET lease_until=now()+interval '90 seconds', heartbeat_at=$2
                 WHERE id=$1 AND state='running'",
            )
            .bind(run_id)
            .bind(now_ms())
            .execute(&pool)
            .await;
        }
    })
    .abort_handle()
}

async fn recover_stale(state: &ToonState) {
    let active = ACTIVE_RUNS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .copied()
        .collect::<Vec<_>>();
    // durable 第二阶段：只有租约已过期且不在本进程活跃集的运行才判中断；
    // 其他副本仍在心跳的运行不受影响。
    // durable 第三阶段：有活跃 toon.agent_run 作业的运行由作业机制
    // 全权负责（worker 崩溃后作业重投递即断点续跑），sweep 不得终态化。
    let _=sqlx::query("UPDATE toonflow.agent_runs SET state='interrupted',error_reason='服务重启导致任务中断',finish_time=$1 WHERE state='running' AND NOT(id=ANY($2)) AND (lease_until IS NULL OR lease_until<now()) AND NOT EXISTS (SELECT 1 FROM toonflow.distributed_jobs j WHERE j.kind=$3 AND j.payload->>'runId'=toonflow.agent_runs.id::text AND j.state IN ('queued','running','retry'))").bind(now_ms()).bind(active).bind(toonflow_agent_jobs::AGENT_RUN_JOB_KIND).execute(&state.pool).await;
}

/// 单次清理：删除早于保留窗口的运行事件，返回删除行数。
/// `retention_days<=0` 视为关闭保留，直接返回 0。
pub async fn prune_agent_run_events(
    pool: &sqlx::PgPool,
    retention_days: i64,
) -> Result<u64, sqlx::Error> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = now_ms() - retention_days.saturating_mul(86_400_000);
    let result = sqlx::query("DELETE FROM toonflow.agent_run_events WHERE create_time < $1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// 周期僵尸运行回收：durable 第三阶段前 recover_stale 只在 chat/start/retry
/// 入口触发，进程崩溃遗留的 running 行要等下一次用户操作才会被标记。
/// 每分钟回收一次（本地活跃集被排除，只处理租约过期的行），gateway 启动时挂载。
pub fn spawn_agent_run_recovery(state: ToonState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            recover_stale(&state).await;
        }
    })
}

/// 事件保留策略：流式 delta 让 agent_run_events 增长很快，按天定期清理
/// 过期事件，避免运行历史无限膨胀。retention_days<=0 视为关闭清理。
/// 任务循环幂等，gateway（单副本）启动时调用一次即可。
pub fn spawn_agent_event_retention(
    pool: sqlx::PgPool,
    retention_days: i64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if retention_days <= 0 {
            warn!("agent run events retention disabled (AGENT_RUN_EVENTS_RETENTION_DAYS<=0)");
            return;
        }
        // tokio interval 首个 tick 立即触发：启动时先清理一次，之后每 6 小时。
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
        loop {
            interval.tick().await;
            match prune_agent_run_events(&pool, retention_days).await {
                Ok(deleted) => {
                    if deleted > 0 {
                        info!(deleted, retention_days, "pruned expired agent run events");
                    }
                }
                Err(error) => warn!(%error, "failed to prune agent run events"),
            }
        }
    })
}

/// 对齐方案 P1 断点续跑：从数据库产物推断已完成阶段。全部为零时返回
/// None，走全新运行；有任何产物时构建恢复指令注入重试请求。
fn build_resume_directive(
    script_name: Option<&str>,
    script_chars: usize,
    derive_count: i64,
    storyboards_total: i64,
    storyboard_done: i64,
    storyboard_failed: i64,
) -> Option<String> {
    if script_chars == 0 && storyboards_total == 0 && derive_count == 0 {
        return None;
    }
    let mut completed = Vec::new();
    if script_chars > 0 {
        completed.push(format!(
            "- 剧本《{}》已存在（{script_chars} 字）",
            script_name.unwrap_or("未命名")
        ));
    }
    if derive_count > 0 {
        completed.push(format!("- 已创建 {derive_count} 套衍生造型"));
    }
    if storyboards_total > 0 {
        let pending = storyboards_total - storyboard_done - storyboard_failed;
        completed.push(format!(
            "- 分镜表已写入 {storyboards_total} 条：{storyboard_done} 张图片已完成，{storyboard_failed} 张失败，{pending} 张未生成"
        ));
    }
    let next_step = if storyboard_failed > 0 {
        "先用分镜图片生成工具逐条重试『生成失败』的分镜；失败原因见分镜行 reason。"
    } else if storyboards_total > storyboard_done {
        "生成分镜表中仍为『未生成』的分镜图片。"
    } else if storyboards_total > 0 {
        "分镜图片已齐：核对分镜表完整性与视频轨道，继续后续阶段（视频提示词、候选视频），不要重复出图。"
    } else {
        "从衍生造型确认后的下一阶段继续，不要重新提取资产或重建剧本。"
    };
    Some(format!(
        "【断点续跑恢复指令】\n上一轮运行已完成以下阶段，产物已持久化，禁止重做或删除重建：\n{}\n请从第一个未完成阶段继续：{next_step}\n不得重新生成剧本，不得清空分镜表；现有分镜数量与分镜表一致时只能调用 update_storyboard。",
        completed.join("\n")
    ))
}

async fn production_resume_context(
    pool: &sqlx::PgPool,
    project_id: Option<i64>,
    script_id: Option<i64>,
) -> Option<String> {
    let (project_id, script_id) = (project_id?, script_id?);
    let script: Option<(Option<String>, i64)> = sqlx::query_as(
        "SELECT name,char_length(coalesce(content,'')) FROM toonflow.scripts WHERE id=$1 AND project_id=$2",
    )
    .bind(script_id)
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (script_name, script_chars) = script?;
    let derive_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM toonflow.assets WHERE project_id=$1 AND script_id=$2 AND parent_asset_id IS NOT NULL",
    )
    .bind(project_id)
    .bind(script_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let boards: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT count(*),
                count(*) FILTER (WHERE state='已完成'),
                count(*) FILTER (WHERE state='生成失败')
         FROM toonflow.storyboards WHERE project_id=$1 AND script_id=$2",
    )
    .bind(project_id)
    .bind(script_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (total, done, failed) = boards.unwrap_or((0, 0, 0));
    build_resume_directive(
        script_name.as_deref(),
        script_chars as usize,
        derive_count,
        total,
        done,
        failed,
    )
}

pub async fn retry(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(source): Json<RunIdRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    require(&user, "toon:project:update")?;
    authorize_run(&state, &user, source.id).await?;
    recover_stale(&state).await;
    let row:Option<RetryRunRow>=sqlx::query_as("SELECT agent_type,isolation_key,project_id,script_id,input,think,think_level FROM toonflow.agent_runs WHERE id=$1 AND state IN('failed','canceled','interrupted')").bind(source.id).fetch_optional(&state.pool).await.map_err(|_|AppError::internal("failed to load retry run"))?;
    let (agent_type, isolation_key, project_id, script_id, mut content, think, think_level) =
        row.ok_or_else(|| AppError::bad_request("仅失败、中止或中断的运行可重试"))?;
    // 对齐方案 P1 断点续跑：生产 Agent 重试时注入已完成阶段与继续点，
    // 避免整单重放（重做剧本/重建分镜表/重复出图）。
    if agent_type == "productionAgent"
        && let Some(resume) =
            production_resume_context(&state.pool, Some(project_id), script_id).await
    {
        content = format!("{content}\n\n{resume}");
    }
    let request = ChatRequest {
        agent_type,
        isolation_key,
        project_id,
        script_id,
        content,
        think,
        think_level,
    };
    authorize_context(
        &state,
        &user,
        &request.agent_type,
        &request.isolation_key,
        request.project_id,
        request.script_id,
    )
    .await?;
    let run_id = create_run(&state, &request).await?;
    sqlx::query("UPDATE toonflow.agent_runs SET retry_of_id=$2 WHERE id=$1")
        .bind(run_id)
        .bind(source.id)
        .execute(&state.pool)
        .await
        .map_err(|_| AppError::internal("failed to link retry run"))?;
    // durable 第三阶段：与 start 一致，重试运行入队由 worker 执行。
    toonflow_agent_jobs::enqueue_agent_run(&state.pool, run_id, request.project_id)
        .await
        .map_err(AppError::bad_request)?;
    Ok(Json(ApiResponse::new(
        json!({"id":run_id,"state":"running","retryOf":source.id}),
    )))
}

pub async fn memories(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<SessionRequest>,
) -> Result<Json<ApiResponse<Vec<MemoryRow>>>, AppError> {
    require(&user, "toon:project:read")?;
    validate_agent(&request.agent_type)?;
    authorize_session(&state, &user, &request.agent_type, &request.isolation_key).await?;
    let rows=sqlx::query_as("SELECT id,role,content,memory_type,create_time FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 ORDER BY create_time").bind(request.agent_type).bind(request.isolation_key).fetch_all(&state.pool).await.map_err(|_|AppError::internal("failed to list memories"))?;
    Ok(Json(ApiResponse::new(rows)))
}

/// Compatibility shape used by the original Toonflow HTTP client.
/// Legacy callers identify a project rather than an isolation key; support
/// the current `agentType:projectId[:scriptId]` key family without exposing
/// memories from other projects.
pub async fn get_memory_compat(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<LegacyMemoryRequest>,
) -> Result<Json<ApiResponse<Vec<MemoryRow>>>, AppError> {
    require(&user, "toon:project:read")?;
    validate_agent(&request.agent_type)?;
    ensure_project_access(&state.pool, &user, request.project_id).await?;
    let exact_key = format!("{}:{}", request.agent_type, request.project_id);
    let prefix = format!("{}:{}:%", request.agent_type, request.project_id);
    let rows = sqlx::query_as(
        "SELECT id,role,content,memory_type,create_time
         FROM toonflow.agent_memories
         WHERE agent_type=$1 AND (isolation_key=$2 OR isolation_key LIKE $3)
         ORDER BY create_time",
    )
    .bind(request.agent_type)
    .bind(exact_key)
    .bind(prefix)
    .fetch_all(&state.pool)
    .await
    .map_err(|_| AppError::internal("failed to list memories"))?;
    Ok(Json(ApiResponse::new(rows)))
}
pub async fn runs(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<SessionRequest>,
) -> Result<Json<ApiResponse<Vec<RunRow>>>, AppError> {
    require(&user, "toon:project:read")?;
    validate_agent(&request.agent_type)?;
    authorize_session(&state, &user, &request.agent_type, &request.isolation_key).await?;
    let rows=sqlx::query_as("SELECT id,agent_type,isolation_key,project_id,script_id,input,output,state,error_reason,think,think_level,start_time,finish_time,retry_of_id FROM toonflow.agent_runs WHERE agent_type=$1 AND isolation_key=$2 ORDER BY start_time DESC LIMIT 50").bind(request.agent_type).bind(request.isolation_key).fetch_all(&state.pool).await.map_err(|_|AppError::internal("failed to list agent runs"))?;
    Ok(Json(ApiResponse::new(rows)))
}
pub async fn clear(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<ClearMemoryRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    require(&user, "toon:project:update")?;
    validate_agent(&request.agent_type)?;
    authorize_session(&state, &user, &request.agent_type, &request.isolation_key).await?;
    let memory_type = request.memory_type.as_deref().unwrap_or("all");
    if !matches!(memory_type, "message" | "summary" | "all") {
        return Err(AppError::bad_request(
            "memoryType 仅支持 message、summary 或 all",
        ));
    }
    clear_memory_records(
        &state.pool,
        &request.agent_type,
        &request.isolation_key,
        memory_type,
    )
    .await?;
    Ok(Json(ApiResponse::new(json!(true))))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearAllMemoryRequest {
    pub agent_type: Option<String>,
}

pub async fn clear_all(
    user: CurrentUser,
    State(state): State<ToonState>,
    Json(request): Json<ClearAllMemoryRequest>,
) -> Result<Json<ApiResponse<Value>>, AppError> {
    if !user.role_codes.iter().any(|role| role == "super_admin") {
        return Err(AppError::forbidden("仅超级管理员可清理 Agent 全部记忆"));
    }
    let agent_type = request
        .agent_type
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::bad_request("agentType 必须指定"))?;
    validate_agent(agent_type)?;
    let rows = sqlx::query("DELETE FROM toonflow.agent_memories WHERE agent_type=$1")
        .bind(agent_type)
        .execute(&state.pool)
        .await
        .map_err(|_| AppError::internal("failed to clear all agent memories"))?;
    Ok(Json(ApiResponse::new(json!({
        "deleted": rows.rows_affected()
    }))))
}

pub(crate) async fn clear_memory_records(
    pool: &sqlx::PgPool,
    agent_type: &str,
    isolation_key: &str,
    memory_type: &str,
) -> Result<(), AppError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|_| AppError::internal("failed to clear memories"))?;
    if memory_type == "summary" {
        sqlx::query("UPDATE toonflow.agent_memories SET summarized=false WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='message' AND id IN (SELECT jsonb_array_elements_text(related_message_ids)::bigint FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='summary')")
            .bind(agent_type).bind(isolation_key).execute(&mut *tx).await
            .map_err(|_| AppError::internal("failed to reset summarized memories"))?;
    }
    if memory_type == "message" {
        sqlx::query("DELETE FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND memory_type='summary'")
            .bind(agent_type).bind(isolation_key).execute(&mut *tx).await
            .map_err(|_| AppError::internal("failed to clear related summaries"))?;
    }
    sqlx::query("DELETE FROM toonflow.agent_memories WHERE agent_type=$1 AND isolation_key=$2 AND ($3='all' OR ($3='summary' AND memory_type='summary') OR ($3='message' AND memory_type='message'))")
        .bind(agent_type).bind(isolation_key).bind(memory_type).execute(&mut *tx).await
        .map_err(|_| AppError::internal("failed to clear memories"))?;
    tx.commit()
        .await
        .map_err(|_| AppError::internal("failed to commit memory clear"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DeltaBatcher, build_resume_directive, format_chapter_ranges, parse_native_tool_arguments,
        MEMORY_CONTEXT, MEMORY_SUMMARY, PRODUCTION_EXECUTOR_RULES, PRODUCTION_WORLD_PRIORITY,
        decision_rule, parse_tool_calls,
        promote_embedded_tool_calls,
        stop_run_after_tool_failure, terminal_state_for_error, tool_call_protocol,
        tool_catalog, tool_def, tool_names,
    };

    #[test]
    fn native_tool_catalog_never_carries_the_text_tag_protocol() {
        // Both native loops build their system prompt from the catalog; the
        // `<tool_call>` protocol belongs to the text fallback only.
        for agent_type in ["scriptAgent", "productionAgent"] {
            let catalog = tool_catalog(agent_type);
            assert!(!catalog.contains("<tool_call>"), "{agent_type}");
            assert!(!catalog.contains("仅输出"), "{agent_type}");
        }
        assert!(tool_call_protocol().contains("<tool_call>"));
    }

    #[test]
    fn embedded_tool_call_text_is_promoted_to_native_calls() {
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": "我来读取事件表。\n<tool_call>{\"name\":\"get_novel_events\",\"arguments\":{\"chapterIndexs\":[1,2]}}</tool_call>\n<tool_call>{\"name\":\"get_planData\",\"arguments\":{\"key\":\"scriptAgent\"}}</tool_call>"
        });
        assert!(promote_embedded_tool_calls(&mut message));
        let calls = message["tool_calls"].as_array().expect("promoted calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["function"]["name"], "get_novel_events");
        assert_eq!(calls[0]["type"], "function");
        assert!(calls[0]["id"].as_str().is_some_and(|id| id.starts_with("call_")));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                calls[0]["function"]["arguments"].as_str().unwrap()
            )
            .unwrap()["chapterIndexs"],
            serde_json::json!([1, 2])
        );
        assert!(message["content"].is_null());
    }

    #[test]
    fn embedded_tool_call_promotion_leaves_other_answers_untouched() {
        // A final answer without valid tags, and a native tool call, stay as is.
        let mut plain =
            serde_json::json!({"role": "assistant", "content": "故事骨架已保存，请查看。"});
        assert!(!promote_embedded_tool_calls(&mut plain));
        assert_eq!(plain["content"], "故事骨架已保存，请查看。");
        let mut invalid =
            serde_json::json!({"role": "assistant", "content": "<tool_call>not json</tool_call>"});
        assert!(!promote_embedded_tool_calls(&mut invalid));
        let mut native = serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "get_planData", "arguments": "{}"}}]
        });
        assert!(!promote_embedded_tool_calls(&mut native));
        assert_eq!(native["tool_calls"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn memory_prompts_expose_their_placeholders() {
        for placeholder in ["{relevant}", "{summaries}", "{recent}"] {
            assert!(MEMORY_CONTEXT.contains(placeholder));
        }
        assert!(MEMORY_SUMMARY.contains("{max}"));
    }

    #[test]
    fn executor_rules_keep_paid_generation_and_derivatives_safe() {
        // Production sub-agents no longer receive the decision-layer rules;
        // their shared discipline keeps the constraints that bind them.
        assert!(PRODUCTION_EXECUTOR_RULES.contains("基础人物禁止直接进入分镜"));
        assert!(PRODUCTION_EXECUTOR_RULES.contains("不得为已完成内容重复付费生成"));
        assert!(PRODUCTION_EXECUTOR_RULES.contains("以实际保存结果为完成依据"));
        assert!(PRODUCTION_WORLD_PRIORITY.contains("专业手册不得覆盖项目事实或用户明确修改"));
    }

    #[test]
    fn production_pipeline_matches_the_alignment_plan() {
        // docs/toonflow-agent-alignment-plan.md P1: the director plan may run
        // first; paid derivative images only block the steps that use them.
        let rule = decision_rule("productionAgent").text;
        let director = rule.find("导演规划 → 按需人物造型衍生分析").expect("director first");
        let generate = rule.find("用户确认后生成所需衍生图片").expect("generate stage");
        let table = rule.find("分镜表（保存后自动复审）").expect("table stage");
        assert!(director < generate && generate < table);
        assert!(rule.contains("基础人物禁止直接进入分镜"));
        assert!(rule.contains("图片未就绪只阻挡依赖它的步骤（分镜图、视频）"));
        assert!(rule.contains("同一轮不再重复调用监制"));
        assert!(rule.contains("视频生成、配音和成片导出不在 Agent 流程内"));
    }

    #[test]
    fn sub_agent_tool_descriptions_share_the_pipeline_stage_numbering() {
        let stage = |tool: &str| {
            let definition = tool_def(tool);
            let description = definition["function"]["description"]
                .as_str()
                .unwrap();
            description[description.find('【').unwrap()..description.find('】').unwrap() + 3]
                .to_string()
        };
        assert_eq!(stage("run_sub_agent_director_plan"), "【阶段1】");
        assert_eq!(stage("run_sub_agent_derive_assets"), "【阶段2】");
        assert_eq!(stage("run_sub_agent_generate_assets"), "【阶段3】");
        assert_eq!(stage("run_sub_agent_storyboard_table"), "【阶段4】");
        assert_eq!(stage("run_sub_agent_storyboard_panel"), "【阶段5】");
        assert_eq!(stage("run_sub_agent_storyboard_gen"), "【阶段6】");
        assert!(
            tool_def("use_skill")["function"]["parameters"]["properties"]["path"]["description"]
                .as_str()
                .unwrap()
                .ends_with(".md")
        );
    }

    #[test]
    fn delta_batcher_flushes_by_window_and_returns_tail() {
        // 零间隔窗口：每次 push 立即冲刷。
        let batcher = DeltaBatcher::new(std::time::Duration::from_millis(0));
        assert_eq!(batcher.push("a"), Some("a".to_string()));
        assert_eq!(batcher.push("b"), Some("b".to_string()));
        assert_eq!(batcher.take_tail(), None);

        // 长窗口：合并到窗口外的尾部由 take_tail 补齐。
        let batcher = DeltaBatcher::new(std::time::Duration::from_secs(3600));
        let shared = batcher.clone();
        assert_eq!(shared.push("hel"), None);
        assert_eq!(shared.push("lo"), None);
        assert_eq!(batcher.take_tail(), Some("hello".to_string()));
        assert_eq!(batcher.take_tail(), None);
    }

    #[test]
    fn terminal_state_maps_user_abort_to_canceled() {
        assert_eq!(terminal_state_for_error("用户已中止"), "canceled");
        assert_eq!(terminal_state_for_error("模型请求了未授权工具 x"), "failed");
    }

    #[test]
    fn session_keys_bind_history_to_a_canonical_project_and_script() {
        assert_eq!(
            super::session_scope("scriptAgent", "scriptAgent:42:project").unwrap(),
            (42, None)
        );
        assert_eq!(
            super::session_scope("scriptAgent", "scriptAgent:42").unwrap(),
            (42, None)
        );
        assert_eq!(
            super::session_scope("productionAgent", "productionAgent:42:99").unwrap(),
            (42, Some(99))
        );
        assert_eq!(
            super::session_scope("productionAgent", "productionAgent:42:none").unwrap(),
            (42, None)
        );
        for key in [
            "other:42",
            "productionAgent:42:99",
            "scriptAgent:42:99",
            "scriptAgent:42:project:extra",
            "scriptAgent:-1",
            "scriptAgent:042",
            "scriptAgent:0",
            "unscoped",
        ] {
            assert!(
                super::session_scope("scriptAgent", key).is_err(),
                "accepted {key}"
            );
        }
    }

    #[test]
    fn scoped_skill_access_does_not_grant_supervision_write_tools() {
        let tools = super::scoped_production_tools(&["get_flowData", "use_skill"]);
        assert_eq!(tools, ["get_flowData", "use_skill", "read_skill_file"]);
        assert!(!tools.contains(&"set_flowData"));
        assert!(!tools.contains(&"generate_deriveAsset"));
        let definition = super::tool_def("add_deriveAsset");
        assert_eq!(
            definition["function"]["parameters"]["properties"]["id"]["type"],
            serde_json::json!(["integer", "null"])
        );
    }

    #[test]
    fn formats_available_chapters_as_compact_ranges() {
        assert_eq!(format_chapter_ranges(&[]), "无");
        assert_eq!(
            format_chapter_ranges(&[1, 2, 3, 5, 8, 9, 10]),
            "1-3、5、8-10"
        );
    }

    #[test]
    fn script_pipeline_requires_concrete_recommendations_for_a_chapter_range() {
        let rule = decision_rule("scriptAgent").text;
        assert!(rule.contains("主动给出明确的推荐集数、单集时长"));
        assert!(rule.contains("禁止仅显示“待确认”"));
        assert!(rule.contains("参数未全部确认前，不得调用任何生成或保存工具"));
    }

    #[test]
    fn sub_agent_and_supervision_failures_stop_the_parent_run() {
        assert!(stop_run_after_tool_failure("run_sub_agent_storySkeleton"));
        assert!(stop_run_after_tool_failure("run_sub_agent_supervision"));
        assert!(stop_run_after_tool_failure("run_supervision_agent"));
        assert!(!stop_run_after_tool_failure("get_novel_events"));
    }

    #[test]
    fn parses_multiple_tool_calls() {
        let calls = parse_tool_calls(
            r#"<tool_call>{"name":"get_flowData","arguments":{"key":"scriptPlan"}}</tool_call><tool_call>{"name":"generate_storyboard","arguments":{"ids":[1,2]}}</tool_call>"#,
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "get_flowData");
        assert_eq!(calls[1].1["ids"], serde_json::json!([1, 2]));
    }

    #[test]
    fn ignores_invalid_tool_payload() {
        assert!(parse_tool_calls("<tool_call>not-json</tool_call>").is_empty());
    }

    #[test]
    fn production_agent_is_authorized_to_retrieve_its_memory() {
        assert!(tool_names("productionAgent").contains(&"deepRetrieve"));
    }

    #[test]
    fn invalid_native_tool_arguments_can_be_returned_to_the_model_for_repair() {
        assert!(parse_native_tool_arguments(r#"{"key":"assets"}"#).is_ok());
        assert!(parse_native_tool_arguments(r#"{"key":"assets""#).is_err());
    }

    #[test]
    fn resume_directive_skips_fresh_projects_and_targets_failed_images() {
        // 全新项目：无产物，走全新运行。
        assert!(build_resume_directive(None, 0, 0, 0, 0, 0).is_none());
        // 有失败分镜：指令要求先重试失败项。
        let directive = build_resume_directive(Some("第1集"), 1200, 3, 8, 5, 2).unwrap();
        assert!(directive.contains("剧本《第1集》已存在（1200 字）"));
        assert!(directive.contains("已创建 3 套衍生造型"));
        assert!(directive.contains("分镜表已写入 8 条：5 张图片已完成，2 张失败，1 张未生成"));
        assert!(directive.contains("逐条重试『生成失败』的分镜"));
        assert!(directive.contains("禁止重做或删除重建"));
    }

    #[test]
    fn resume_directive_advances_when_images_complete() {
        let directive = build_resume_directive(Some("第2集"), 800, 0, 4, 4, 0).unwrap();
        assert!(directive.contains("分镜图片已齐"));
        assert!(directive.contains("不要重复出图"));
        // 只有剧本、没有分镜：从衍生后的阶段继续。
        let early = build_resume_directive(Some("第3集"), 600, 1, 0, 0, 0).unwrap();
        assert!(early.contains("从衍生造型确认后的下一阶段继续"));
    }
}

#[cfg(test)]
mod agent_event_retention_database_tests {
    use std::time::Duration;

    use rust_toon_framework_database::{DatabaseConfig, connect, migrate};
    use serde_json::json;

    use super::{now_ms, prune_agent_run_events};

    #[tokio::test]
    #[ignore = "run with script/test-database-migrations.sh"]
    async fn prunes_only_events_older_than_the_retention_window() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL is required");
        let config = DatabaseConfig::new(url, 1, 5, Duration::from_secs(10)).unwrap();
        let pool = connect(&config).await.unwrap();
        migrate(&pool).await.unwrap();
        let project_id = 9_300_000_i64;
        let run_id = 9_300_001_i64;
        sqlx::query("DELETE FROM toonflow.projects WHERE id=$1")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO toonflow.projects(id,name,create_time,update_time) VALUES($1,'agent event retention test',0,0)")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO toonflow.agent_runs(id,agent_type,isolation_key,project_id,input,state,start_time) VALUES($1,'scriptAgent','test:retention',$2,'go','success',0)")
            .bind(run_id)
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        let now = now_ms();
        let day = 86_400_000_i64;
        // 40 天前的事件落入 30 天保留窗口之外；1 天前的必须存活。
        for (id, create_time) in [(9_300_010_i64, now - 40 * day), (9_300_011_i64, now - day)] {
            sqlx::query("INSERT INTO toonflow.agent_run_events(id,run_id,event_type,data,create_time) VALUES($1,$2,'delta',$3,$4)")
                .bind(id)
                .bind(run_id)
                .bind(json!({"text":"chunk"}))
                .bind(create_time)
                .execute(&pool)
                .await
                .unwrap();
        }

        let deleted = prune_agent_run_events(&pool, 30).await.unwrap();
        assert!(deleted >= 1, "expected the stale event to be pruned");
        let surviving: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM toonflow.agent_run_events WHERE run_id=$1 ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(surviving, vec![9_300_011]);

        // 关闭保留（<=0）时不删除任何行。
        let disabled = prune_agent_run_events(&pool, 0).await.unwrap();
        assert_eq!(disabled, 0);
        let remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM toonflow.agent_run_events WHERE run_id=$1")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, 1);

        sqlx::query("DELETE FROM toonflow.projects WHERE id=$1")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod agent_run_lifecycle_database_tests {
    use std::time::Duration;

    use rust_toon_framework_database::{DatabaseConfig, connect, migrate};

    use super::{latest_running_run, mark_run_canceled};

    #[tokio::test]
    #[ignore = "run with script/test-database-migrations.sh"]
    async fn latest_running_run_and_guarded_cancellation_round_trip() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL is required");
        let config = DatabaseConfig::new(url, 1, 5, Duration::from_secs(10)).unwrap();
        let pool = connect(&config).await.unwrap();
        migrate(&pool).await.unwrap();
        let project_id = 9_400_000_i64;
        let isolation = "test:run:lifecycle";
        sqlx::query("DELETE FROM toonflow.projects WHERE id=$1")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO toonflow.projects(id,name,create_time,update_time) VALUES($1,'agent run lifecycle test',0,0)")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM toonflow.agent_runs WHERE isolation_key=$1")
            .bind(isolation)
            .execute(&pool)
            .await
            .unwrap();

        // 无运行时查询为空。
        assert_eq!(
            latest_running_run(&pool, "scriptAgent", isolation)
                .await
                .unwrap(),
            None
        );

        // 两条 running：返回 start_time 最新的那条。
        for (run_id, start_time) in [(9_400_010_i64, 1_000_i64), (9_400_011, 2_000)] {
            sqlx::query("INSERT INTO toonflow.agent_runs(id,agent_type,isolation_key,project_id,input,state,start_time) VALUES($1,'scriptAgent',$2,$3,'go','running',$4)")
                .bind(run_id)
                .bind(isolation)
                .bind(project_id)
                .bind(start_time)
                .execute(&pool)
                .await
                .unwrap();
        }
        assert_eq!(
            latest_running_run(&pool, "scriptAgent", isolation)
                .await
                .unwrap(),
            Some((9_400_011, 2_000))
        );

        // 守卫式取消只影响 running 行，重复取消返回 false。
        assert!(
            mark_run_canceled(&pool, 9_400_011, "用户已中止")
                .await
                .unwrap()
        );
        assert!(
            !mark_run_canceled(&pool, 9_400_011, "用户已中止")
                .await
                .unwrap()
        );
        assert_eq!(
            latest_running_run(&pool, "scriptAgent", isolation)
                .await
                .unwrap(),
            Some((9_400_010, 1_000))
        );

        // 其他隔离键互不可见。
        assert_eq!(
            latest_running_run(&pool, "productionAgent", isolation)
                .await
                .unwrap(),
            None
        );

        sqlx::query("DELETE FROM toonflow.projects WHERE id=$1")
            .bind(project_id)
            .execute(&pool)
            .await
            .unwrap();
    }
}

/// durable 第三阶段：worker 侧 Agent 运行执行入口（分布式作业协议）。
/// 作业重试只发生在 worker 崩溃（租约过期重投递）之后——运行行仍为
/// `running`，注入断点续跑指令继续推进；运行到达任意终态即作业成功。
/// 用户在排队/执行期间取消的运行直接按 canceled 收尾。
#[derive(Debug, FromRow)]
struct AgentJobRunRow {
    agent_type: String,
    isolation_key: String,
    project_id: i64,
    script_id: Option<i64>,
    input: String,
    think: bool,
    think_level: i32,
    state: String,
    cancel_requested: bool,
}

pub async fn execute_distributed_agent_run(
    pool: &sqlx::PgPool,
    job_id: i64,
    task_id: i64,
    lease_token: uuid::Uuid,
    attempt: i32,
    payload: Value,
) -> Result<Value, String> {
    let _ = (job_id, lease_token); // 作业租约由框架管理；运行行由 RunLease 续租
    let run_id = payload
        .get("runId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "payload 缺少 runId".to_string())?;
    let row: Option<AgentJobRunRow> = sqlx::query_as(
        "SELECT agent_type,isolation_key,project_id,script_id,input,think,think_level,state,cancel_requested
         FROM toonflow.agent_runs WHERE id=$1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| format!("载入 Agent 运行失败：{error}"))?;
    let Some(row) = row else {
        // 运行行已随项目删除级联清理：作业直接成功收尾。
        toonflow_agent_jobs::finish_agent_run_task(pool, task_id, "failed", Some("运行行不存在"))
            .await;
        return Ok(json!({"runId": run_id, "state": "missing"}));
    };
    if row.state != "running" {
        // 排队期间被停止/重试链路终态化的运行：作业照常成功收尾。
        toonflow_agent_jobs::finish_agent_run_task(
            pool,
            task_id,
            &row.state,
            Some(row.state.as_str()),
        )
        .await;
        return Ok(json!({"runId": run_id, "state": row.state}));
    }
    if row.cancel_requested {
        let _ = mark_run_canceled(pool, run_id, "用户已中止").await;
        toonflow_agent_jobs::finish_agent_run_task(pool, task_id, "canceled", Some("用户已中止"))
            .await;
        return Ok(json!({"runId": run_id, "state": "canceled"}));
    }

    let agent_type = row.agent_type.clone();
    let mut content = row.input;
    // 断点续跑（对齐方案 P1）：作业重试时注入已完成阶段与继续点，
    // 避免整单重放；scriptAgent 侧由 scriptEpisodes 检查点天然防重。
    if attempt > 1
        && agent_type == "productionAgent"
        && let Some(resume) =
            production_resume_context(pool, Some(row.project_id), row.script_id).await
    {
        content = format!("{content}\n\n{resume}");
    }
    let request = ChatRequest {
        agent_type: agent_type.clone(),
        isolation_key: row.isolation_key,
        project_id: row.project_id,
        script_id: row.script_id,
        content,
        think: row.think,
        think_level: row.think_level,
    };
    let Ok(agent_key) = agent_key_for(&agent_type) else {
        toonflow_agent_jobs::finish_agent_run_task(
            pool,
            task_id,
            "failed",
            Some("未知 Agent 类型"),
        )
        .await;
        return Ok(json!({"runId": run_id, "state": "failed"}));
    };

    let tokens = TokenService::new(
        SecurityConfig::from_env().map_err(|error| format!("worker 缺少 JWT 配置：{error:?}"))?,
    );
    let state = ToonState::new(pool.clone(), tokens);
    // 无头执行：发射器通道已关闭（send 静默丢弃），事件/增量/记忆
    // 照常落库；前端经 run:active + 事件回放或会话尾随转发消费。
    let emitter = WsEmitter::detached();
    let target = LiveRunTarget {
        msg_id: uuid::Uuid::new_v4().to_string(),
        text_cid: uuid::Uuid::new_v4().to_string(),
        run_id,
    };
    let (_abort_tx, abort_rx) = watch::channel(false);
    let result = run_with_emitter(&state, &request, agent_key, &emitter, &target, abort_rx).await;

    let final_state: String =
        sqlx::query_scalar("SELECT state FROM toonflow.agent_runs WHERE id=$1")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "failed".to_string());
    let reason = match &result {
        Ok(_) => None,
        Err(error) => Some(error.as_str()),
    };
    toonflow_agent_jobs::finish_agent_run_task(pool, task_id, &final_state, reason).await;
    Ok(json!({"runId": run_id, "state": final_state}))
}

#[cfg(test)]
mod agent_job_database_tests {
    use std::time::Duration;

    use rust_toon_framework_database::{DatabaseConfig, connect, migrate};
    use rust_toon_framework_security::{SecurityConfig, TokenService};
    use serde_json::json;

    use super::{execute_distributed_agent_run, recover_stale};
    use crate::ToonState;
    use crate::toonflow_agent_jobs::enqueue_agent_run;

    /// 每个测试用独立 ID 段：用例并行运行，共享固定 ID 会互相删除数据。
    const ENQUEUE_BASE: i64 = 9_751_000;
    const RECOVER_BASE: i64 = 9_752_000;
    const EXECUTE_BASE: i64 = 9_753_000;

    async fn setup(base: i64) -> (sqlx::PgPool, ToonState) {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL is required");
        let config = DatabaseConfig::new(url, 1, 5, Duration::from_secs(10)).unwrap();
        let pool = connect(&config).await.unwrap();
        migrate(&pool).await.unwrap();
        let tokens = TokenService::new(
            SecurityConfig::new(
                "agent-job-test-secret-with-at-least-32b",
                "test",
                "test",
                Duration::from_secs(60),
            )
            .unwrap(),
        );
        let state = ToonState::new(pool.clone(), tokens);
        cleanup(&pool, base).await;
        (pool, state)
    }

    async fn cleanup(pool: &sqlx::PgPool, base: i64) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM toonflow.distributed_jobs WHERE kind='toon.agent_run' AND payload->>'runId' IN ('{base}1','{base}2')"
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM toonflow.tasks WHERE task_class='text' AND input->>'runId' IN ('{base}1','{base}2')"
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM toonflow.agent_runs WHERE id IN ({base}1,{base}2)"
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM toonflow.projects WHERE id = {base}"
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_project(pool: &sqlx::PgPool, base: i64) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO toonflow.projects(id,name,create_time,update_time) VALUES({base},'agent job test',0,0)"
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &sqlx::PgPool, base: i64, run_id: i64, state: &str, cancel: bool) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO toonflow.agent_runs(id,agent_type,isolation_key,project_id,input,state,think,think_level,start_time,cancel_requested,lease_until)
             VALUES({run_id},'scriptAgent','scriptAgent:{base}:project',{base},'hi','{state}',false,0,0,{cancel},now()-interval '5 minutes')"
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    /// 入队：隐藏任务行 + 作业行幂等；同一运行重复入队复用同一作业。
    #[tokio::test]
    #[ignore = "run with script/test-database-migrations.sh"]
    async fn enqueue_creates_hidden_task_and_is_idempotent() {
        let base = ENQUEUE_BASE;
        let (pool, _state) = setup(base).await;
        seed_project(&pool, base).await;
        seed_run(&pool, base, base + 1, "running", false).await;

        let job_id = enqueue_agent_run(&pool, base + 1, base).await.unwrap();
        let again = enqueue_agent_run(&pool, base + 1, base).await.unwrap();
        assert_eq!(job_id, again, "重复入队必须复用同一作业");

        let (task_class, task_state): (String, String) = sqlx::query_as(
            "SELECT t.task_class,t.state FROM toonflow.tasks t
             JOIN toonflow.distributed_jobs j ON j.task_id=t.id WHERE j.id=$1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(task_class, "text", "聊天入队使用任务页隐藏的 task_class");
        assert_eq!(task_state, "running");
        let (kind, attempts_max): (String, i32) =
            sqlx::query_as("SELECT kind,max_attempts FROM toonflow.distributed_jobs WHERE id=$1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "toon.agent_run");
        assert_eq!(attempts_max, 3);
        cleanup(&pool, base).await;
    }

    /// recover_stale 跳过有活跃作业的运行（生命周期归作业机制），
    /// 无作业且租约过期的运行照旧判 interrupted。
    #[tokio::test]
    #[ignore = "run with script/test-database-migrations.sh"]
    async fn recover_stale_skips_runs_with_live_agent_jobs() {
        let base = RECOVER_BASE;
        let (pool, state) = setup(base).await;
        seed_project(&pool, base).await;
        seed_run(&pool, base, base + 1, "running", false).await;
        seed_run(&pool, base, base + 2, "running", false).await;
        enqueue_agent_run(&pool, base + 1, base).await.unwrap();

        recover_stale(&state).await;
        let (with_job, without_job): (String, String) = sqlx::query_as(
            "SELECT (SELECT state FROM toonflow.agent_runs WHERE id=$1),
                    (SELECT state FROM toonflow.agent_runs WHERE id=$2)",
        )
        .bind(base + 1)
        .bind(base + 2)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(with_job, "running", "有活跃作业的运行不得被 sweep 终态化");
        assert_eq!(
            without_job, "interrupted",
            "无作业且租约过期的运行照旧判中断"
        );
        cleanup(&pool, base).await;
    }

    /// 已请求取消的运行：worker 执行入口直接按 canceled 收尾（作业成功），
    /// 不调用模型；终态后隐藏任务行同步落终态。
    #[tokio::test]
    #[ignore = "run with script/test-database-migrations.sh"]
    async fn execute_finalizes_cancelled_runs_without_model_calls() {
        let base = EXECUTE_BASE;
        let (pool, _state) = setup(base).await;
        seed_project(&pool, base).await;
        seed_run(&pool, base, base + 1, "running", true).await;
        let job_id = enqueue_agent_run(&pool, base + 1, base).await.unwrap();
        let task_id: i64 =
            sqlx::query_scalar("SELECT task_id FROM toonflow.distributed_jobs WHERE id=$1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();

        let result = execute_distributed_agent_run(
            &pool,
            job_id,
            task_id,
            uuid::Uuid::new_v4(),
            1,
            json!({"runId": base + 1}),
        )
        .await
        .unwrap();
        assert_eq!(result["state"], json!("canceled"));
        let run_state: String =
            sqlx::query_scalar("SELECT state FROM toonflow.agent_runs WHERE id=$1")
                .bind(base + 1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(run_state, "canceled");
        let task_state: String = sqlx::query_scalar("SELECT state FROM toonflow.tasks WHERE id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(task_state, "failed", "取消的运行以 failed 任务行收尾");
        cleanup(&pool, base).await;
    }
}
