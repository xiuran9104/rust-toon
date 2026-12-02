#!/usr/bin/env bash
set -euo pipefail

postgres_container="rust-toon-gateway-e2e-postgres"
redis_container="rust-toon-gateway-e2e-redis"
s3_container="rust-toon-gateway-e2e-s3"
nats_container="rust-toon-gateway-e2e-nats"
postgres_port="${TEST_GATEWAY_POSTGRES_PORT:-55436}"
redis_port="${TEST_GATEWAY_REDIS_PORT:-56380}"
s3_port="${TEST_GATEWAY_S3_PORT:-59000}"
nats_port="${TEST_GATEWAY_NATS_PORT:-54225}"
nats_monitor_port="${TEST_GATEWAY_NATS_MONITOR_PORT:-58225}"
gateway_port="${TEST_GATEWAY_PORT:-58081}"
worker_port="${TEST_GATEWAY_WORKER_PORT:-58104}"
s3_image="${S3_IMAGE:-rustfs/rustfs:1.0.0}"
work_dir="$(mktemp -d)"
gateway_pid=""
worker_pid=""
completed=false

cleanup() {
  for process_id in "$gateway_pid" "$worker_pid"; do
    if [[ -n "$process_id" ]]; then
      kill "$process_id" >/dev/null 2>&1 || true
      wait "$process_id" >/dev/null 2>&1 || true
    fi
  done
  docker rm -f "$postgres_container" "$redis_container" "$s3_container" "$nats_container" \
    >/dev/null 2>&1 || true
  if [[ "$completed" != true ]]; then
    for log_file in gateway worker; do
      if [[ -f "$work_dir/${log_file}.log" ]]; then
        echo "${log_file} log:" >&2
        tail -n 200 "$work_dir/${log_file}.log" >&2 || true
      fi
    done
  fi
  rm -rf -- "$work_dir"
}
trap cleanup EXIT
docker rm -f "$postgres_container" "$redis_container" "$s3_container" "$nats_container" \
  >/dev/null 2>&1 || true

for command_name in cargo curl docker ffmpeg ffprobe node; do
  command -v "$command_name" >/dev/null || {
    echo "$command_name is required for the gateway E2E test" >&2
    exit 1
  }
done

docker run -d --name "$postgres_container" \
  -e POSTGRES_USER=rust_toon \
  -e POSTGRES_PASSWORD=rust_toon \
  -e POSTGRES_DB=rust_toon_test \
  -p "$postgres_port:5432" postgres:18 >/dev/null
docker run -d --name "$redis_container" \
  -p "$redis_port:6379" redis:8 >/dev/null
docker run -d --name "$s3_container" \
  -e RUSTFS_ACCESS_KEY=rust_toon \
  -e RUSTFS_SECRET_KEY=rust_toon_password \
  -p "$s3_port:9000" "$s3_image" >/dev/null
docker run -d --name "$nats_container" \
  -p "$nats_port:4222" \
  -p "$nats_monitor_port:8222" \
  nats:2 --jetstream --http_port=8222 >/dev/null

for _ in $(seq 1 45); do
  docker exec "$postgres_container" pg_isready -h 127.0.0.1 -p 5432 -U rust_toon -d rust_toon_test >/dev/null 2>&1 && break
  sleep 1
done
docker exec "$postgres_container" pg_isready -h 127.0.0.1 -p 5432 -U rust_toon -d rust_toon_test >/dev/null

for _ in $(seq 1 45); do
  docker exec "$redis_container" redis-cli ping 2>/dev/null | grep -q '^PONG$' && break
  sleep 1
done
docker exec "$redis_container" redis-cli ping | grep -q '^PONG$'

for _ in $(seq 1 45); do
  curl -fsS "http://127.0.0.1:${s3_port}/health" >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS "http://127.0.0.1:${s3_port}/health" >/dev/null

for _ in $(seq 1 45); do
  curl -fsS \
    "http://127.0.0.1:${nats_monitor_port}/healthz?js-enabled-only=true" \
    >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS \
  "http://127.0.0.1:${nats_monitor_port}/healthz?js-enabled-only=true" \
  >/dev/null

cargo build -p rust-toon-gateway

export DATABASE_URL="postgres://rust_toon:rust_toon@127.0.0.1:${postgres_port}/rust_toon_test"
export REDIS_URL="redis://127.0.0.1:${redis_port}"
export JWT_SECRET="gateway-e2e-secret-with-at-least-32-bytes"
export GATEWAY_HOST="127.0.0.1"
export GATEWAY_PORT="$gateway_port"
export S3_ENDPOINT="http://127.0.0.1:${s3_port}"
export S3_ACCESS_KEY="rust_toon"
export S3_SECRET_KEY="rust_toon_password"
export S3_BUCKET="rust-toon"
export READINESS_REQUIRE_REDIS="true"
export READINESS_REQUIRE_OBJECT_STORAGE="true"
export READINESS_REQUIRE_FFMPEG="true"
# durable 第三阶段起 gateway e2e 还覆盖 workflow 崩溃续跑的 state 探针轮询
# 与 worker 驱动的聊天冒烟，路径预算随之放宽（限流器本身由单元测试覆盖）。
export RATE_LIMIT_MAX_REQUESTS="60"
export RUST_LOG="warn"

./target/debug/rust-toon-gateway >"$work_dir/gateway.log" 2>&1 &
gateway_pid="$!"

for _ in $(seq 1 90); do
  curl -fsS "http://127.0.0.1:${gateway_port}/readyz" >/dev/null 2>&1 && break
  if ! kill -0 "$gateway_pid" >/dev/null 2>&1; then
    echo "Gateway exited before becoming ready" >&2
    exit 1
  fi
  sleep 1
done
curl -fsS "http://127.0.0.1:${gateway_port}/readyz" >/dev/null

# durable-worker 第三阶段：Agent 运行由 worker 驱动（toon.agent_run）。
# gateway e2e 同时携带 worker，聊天冒烟即验证「worker 执行 + 网关只入口」。
cargo build -p rust-toon-worker
export NATS_URL="nats://127.0.0.1:${nats_port}"
TOON_WORKER_INSTANCE_ID="gateway-e2e-worker" \
TOON_WORKER_HOST="127.0.0.1" \
TOON_WORKER_PORT="$worker_port" \
./target/debug/rust-toon-worker >"$work_dir/worker.log" 2>&1 &
worker_pid="$!"
for _ in $(seq 1 60); do
  curl -fsS "http://127.0.0.1:${worker_port}/readyz" >/dev/null 2>&1 && break
  if ! kill -0 "$worker_pid" >/dev/null 2>&1; then
    echo "Worker exited before becoming ready" >&2
    exit 1
  fi
  sleep 1
done
curl -fsS "http://127.0.0.1:${worker_port}/readyz" >/dev/null

health_status="$(
  curl -sS \
    -o "$work_dir/health.json" \
    -w '%{http_code}' \
    "http://127.0.0.1:${gateway_port}/health"
)"
if [[ "$health_status" != "200" ]]; then
  echo "Expected legacy /health to return 200; got $health_status" >&2
  exit 1
fi
node -e '
  const fs = require("node:fs");
  const health = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
  if (health.service !== "gateway" || health.status !== "ok" || !health.checked_at) {
    throw new Error(`unexpected legacy health body: ${JSON.stringify(health)}`);
  }
  if ("checkedAt" in health || "checks" in health) {
    throw new Error(`legacy health contract changed: ${JSON.stringify(health)}`);
  }
' "$work_dir/health.json"

# Probe endpoints bypass the deliberately tiny global rate limit.
for _ in $(seq 1 4); do
  curl -fsS "http://127.0.0.1:${gateway_port}/health" >/dev/null
  curl -fsS "http://127.0.0.1:${gateway_port}/livez" >/dev/null
  curl -fsS "http://127.0.0.1:${gateway_port}/readyz" >/dev/null
done

# Metrics are scrape-only operations: they bypass auth/audit/user rate limits,
# use OpenMetrics, and expose bounded route templates rather than query data.
for _ in $(seq 1 4); do
  curl -fsS \
    -D "$work_dir/metrics.headers" \
    "http://127.0.0.1:${gateway_port}/metrics?token=must-not-appear" \
    >"$work_dir/metrics.txt"
done
if ! grep -qi '^content-type: application/openmetrics-text' "$work_dir/metrics.headers"; then
  echo "Gateway /metrics did not return OpenMetrics content type" >&2
  exit 1
fi
if ! grep -q '^rust_toon_http_requests_total' "$work_dir/metrics.txt"; then
  echo "Gateway /metrics did not expose HTTP request counters" >&2
  exit 1
fi
if grep -q 'must-not-appear' "$work_dir/metrics.txt"; then
  echo "Gateway metrics leaked query credentials" >&2
  exit 1
fi

docker exec "$postgres_container" psql -U rust_toon -d rust_toon_test -v ON_ERROR_STOP=1 -c \
  "INSERT INTO toonflow.tasks (id,task_class,state) VALUES (1789003357277804801,'api-contract','completed')" >/dev/null

# The smoke test runs in two passes. The first leaves its project behind and
# reports its id. A run is then inserted as if another session had started it
# and disconnected while it was still executing; the second pass must be told
# about that run and must be able to stop it. Its lease reaches into the
# future so the periodic stale-run sweep leaves it alone.
E2E_TASK_ID="1789003357277804801" E2E_BASE_URL="http://127.0.0.1:${gateway_port}" \
  E2E_KEEP_PROJECT=1 \
  node script/e2e/gateway-smoke.mjs | tee "$work_dir/smoke.log"
smoke_project_id="$(
  tail -n 1 "$work_dir/smoke.log" | node -e '
    let text = "";
    process.stdin
      .on("data", (chunk) => { text += chunk; })
      .on("end", () => {
        const { projectId } = JSON.parse(text);
        if (!Number.isSafeInteger(projectId)) process.exit(1);
        process.stdout.write(String(projectId));
      });
  '
)"
reattach_run_id="$(
  # -q suppresses the "INSERT 0 1" command tag; -At leaves only the returned id.
  docker exec "$postgres_container" psql -U rust_toon -d rust_toon_test -Atqc \
    "INSERT INTO toonflow.agent_runs(agent_type,isolation_key,project_id,input,state,think,think_level,start_time,heartbeat_at,lease_until)
     VALUES('scriptAgent','scriptAgent:${smoke_project_id}:project',${smoke_project_id},'started by a session that disconnected','running',false,0,0,0,now()+interval '10 minutes')
     RETURNING id"
)"
# Inject a running workflow run + node as if an orchestrator on another
# session owned them; the workflow pass must see it running and stop it.
workflow_run_id="$(
  docker exec "$postgres_container" psql -U rust_toon -d rust_toon_test -Atqc \
    "WITH s AS (
       INSERT INTO toonflow.scripts(id,name,content,project_id,create_time)
       VALUES(97000000000001,'gateway-e2e wf script','',${smoke_project_id},0) RETURNING id
     ), d AS (
       INSERT INTO toonflow.workflow_definitions(id,project_id,script_id,version,create_time,update_time)
       VALUES(97000000000002,${smoke_project_id},(SELECT id FROM s),1,0,0) RETURNING id
     ), r AS (
       INSERT INTO toonflow.workflow_runs(id,workflow_definition_id,project_id,script_id,definition_version,state,create_time,lease_until,heartbeat_at)
       VALUES(97000000000003,(SELECT id FROM d),${smoke_project_id},(SELECT id FROM s),1,'running',0,now()+interval '30 minutes',0) RETURNING id
     ), n AS (
       INSERT INTO toonflow.workflow_node_runs(id,workflow_run_id,node_id,node_type,state,input,create_time,lease_until,heartbeat_at)
       VALUES(97000000000004,(SELECT id FROM r),'director','director.plan','running','{}'::jsonb,0,now()+interval '30 minutes',0) RETURNING id
     )
     SELECT r.id FROM r"
)"
E2E_TASK_ID="1789003357277804801" E2E_BASE_URL="http://127.0.0.1:${gateway_port}" \
  E2E_REATTACH_PROJECT_ID="$smoke_project_id" E2E_REATTACH_RUN_ID="$reattach_run_id" \
  E2E_WORKFLOW_PROJECT_ID="$smoke_project_id" E2E_WORKFLOW_RUN_ID="$workflow_run_id" \
  node script/e2e/gateway-smoke.mjs

# durable-worker 第三阶段：注入崩溃续跑 fixtures——run A 死在 running 节点
# 上（节点与运行租约都过期，脚本节点纯读可重驱动到 success）；run B 在死前
# 收到取消请求（cancel_requested=true）。第一次 state 探针的内联回收必须
# 认领 A 并重驱动到 success，B 按 cancelled 收尾且不复活。
resume_project_id=97000000000100
# heredoc（单引号定界符）零展开：JSON 定义里的双引号/美元符无需转义。
cat > "$work_dir/resume_fixtures.sql" <<'RESUME_SQL'
INSERT INTO toonflow.projects(id,name,create_time,update_time) VALUES(97000000000100,'gateway-e2e wf resume',0,0);
INSERT INTO toonflow.scripts(id,name,content,project_id,create_time)
  VALUES(97000000000101,'resume script','第一集剧本正文',97000000000100,0);
INSERT INTO toonflow.workflow_definitions(id,project_id,script_id,version,definition,active,create_time,update_time)
  VALUES(97000000000102,97000000000100,97000000000101,1,
    '{"schemaVersion":1,"nodes":[{"id":"s1","type":"script.source","position":{"x":0,"y":0},"config":{}},{"id":"s2","type":"script.source","position":{"x":1,"y":0},"config":{}}],"edges":[{"id":"e1","source":"s1","target":"s2"}]}'::jsonb,
    true,0,0);
INSERT INTO toonflow.workflow_runs(id,workflow_definition_id,project_id,script_id,definition_version,state,trigger_type,input,create_time,lease_until,heartbeat_at,resume_count)
  VALUES(97000000000103,97000000000102,97000000000100,97000000000101,1,'running','manual','{}'::jsonb,0,now()-interval '5 minutes',0,0);
INSERT INTO toonflow.workflow_node_runs(id,workflow_run_id,node_id,node_type,attempt,state,input,output,create_time,lease_until,heartbeat_at)
  VALUES(97000000000104,97000000000103,'s1','script.source',1,'success','{}'::jsonb,'{"scriptId":97000000000101}'::jsonb,0,now()-interval '5 minutes',0),
        (97000000000105,97000000000103,'s2','script.source',1,'running','{}'::jsonb,NULL,0,now()-interval '5 minutes',0);
INSERT INTO toonflow.workflow_runs(id,workflow_definition_id,project_id,script_id,definition_version,state,trigger_type,input,create_time,lease_until,heartbeat_at,resume_count,cancel_requested)
  VALUES(97000000000106,97000000000102,97000000000100,97000000000101,1,'running','manual','{}'::jsonb,0,now()-interval '5 minutes',0,0,true);
INSERT INTO toonflow.workflow_node_runs(id,workflow_run_id,node_id,node_type,attempt,state,input,create_time,lease_until,heartbeat_at)
  VALUES(97000000000107,97000000000106,'s1','script.source',1,'running','{}'::jsonb,0,now()-interval '5 minutes',0);
RESUME_SQL
docker exec -i "$postgres_container" psql -U rust_toon -d rust_toon_test -v ON_ERROR_STOP=1 \
  <"$work_dir/resume_fixtures.sql" >/dev/null

E2E_TASK_ID="1789003357277804801" E2E_BASE_URL="http://127.0.0.1:${gateway_port}" \
  E2E_REATTACH_PROJECT_ID="$smoke_project_id" E2E_REATTACH_RUN_ID="$reattach_run_id" \
  E2E_WORKFLOW_RESUME_RUN_ID=97000000000103 E2E_WORKFLOW_CANCELLED_RUN_ID=97000000000106 \
  node script/e2e/gateway-smoke.mjs

resume_counts="$(
  docker exec "$postgres_container" psql -U rust_toon -d rust_toon_test -Atqc \
    "SELECT resume_count FROM toonflow.workflow_runs WHERE id=97000000000103"
)"
if [[ "$resume_counts" -lt 1 ]]; then
  echo "crash-resume fixture was not claimed (resume_count=$resume_counts)" >&2
  exit 1
fi
cat > "$work_dir/resume_cleanup.sql" <<'RESUME_SQL'
DELETE FROM toonflow.workflow_node_runs WHERE workflow_run_id IN (97000000000103,97000000000106);
DELETE FROM toonflow.workflow_runs WHERE id IN (97000000000103,97000000000106);
DELETE FROM toonflow.workflow_definitions WHERE id=97000000000102;
DELETE FROM toonflow.scripts WHERE id=97000000000101;
DELETE FROM toonflow.projects WHERE id=97000000000100;
RESUME_SQL
docker exec -i "$postgres_container" psql -U rust_toon -d rust_toon_test -v ON_ERROR_STOP=1 \
  <"$work_dir/resume_cleanup.sql" >/dev/null

sleep 1

sleep 1
probe_audit_count="$(
  docker exec "$postgres_container" psql -U rust_toon -d rust_toon_test -Atc \
    "SELECT count(*) FROM public.infra_api_access_log WHERE request_url IN ('/health','/livez','/readyz','/metrics')"
)"
if [[ "$probe_audit_count" != "0" ]]; then
  echo "Operations probes polluted the API audit log: $probe_audit_count rows" >&2
  exit 1
fi

# The object-store probe uses the configured credentials and bucket rather
# than the storage engine's anonymous process-health endpoint.
docker stop "$s3_container" >/dev/null
curl -fsS "http://127.0.0.1:${gateway_port}/livez" >/dev/null
curl -fsS "http://127.0.0.1:${gateway_port}/health" >/dev/null
object_storage_readiness_status="$(
  curl -sS \
    -o "$work_dir/object-storage-not-ready.json" \
    -w '%{http_code}' \
    "http://127.0.0.1:${gateway_port}/readyz"
)"
if [[ "$object_storage_readiness_status" != "503" ]]; then
  echo "Expected /readyz to return 503 after object storage stopped; got $object_storage_readiness_status" >&2
  exit 1
fi
node -e '
  const fs = require("node:fs");
  const health = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
  if (health.status !== "unavailable" || health.checks?.objectStorage?.status !== "failed") {
    throw new Error(`unexpected object-storage readiness body: ${JSON.stringify(health)}`);
  }
' "$work_dir/object-storage-not-ready.json"
docker start "$s3_container" >/dev/null
for _ in $(seq 1 45); do
  curl -fsS "http://127.0.0.1:${gateway_port}/readyz" >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS "http://127.0.0.1:${gateway_port}/readyz" >/dev/null

# Liveness must remain green while readiness turns red when a required
# dependency disappears. This catches probes that only return a static 200.
docker stop "$redis_container" >/dev/null
curl -fsS "http://127.0.0.1:${gateway_port}/livez" >/dev/null
curl -fsS "http://127.0.0.1:${gateway_port}/health" >/dev/null
readiness_status="$(
  curl -sS \
    -o "$work_dir/not-ready.json" \
    -w '%{http_code}' \
    "http://127.0.0.1:${gateway_port}/readyz"
)"
if [[ "$readiness_status" != "503" ]]; then
  echo "Expected /readyz to return 503 after Redis stopped; got $readiness_status" >&2
  exit 1
fi
node -e '
  const fs = require("node:fs");
  const health = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
  if (health.status !== "unavailable" || health.checks?.redis?.status !== "failed") {
    throw new Error(`unexpected readiness body: ${JSON.stringify(health)}`);
  }
' "$work_dir/not-ready.json"

echo "gateway readiness failure transition passed"
completed=true
