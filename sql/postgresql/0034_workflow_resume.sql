-- 0034: durable-worker 第三阶段——workflow 运行自动续跑。
-- resume_count 记录自动认领续跑次数（编排器/执行体死亡的孤儿运行由
-- 存活副本按租约过期认领并重驱动），达到上限后回退为失败 + 人工重试，
-- 防止毒丸运行在多副本间无限循环。
ALTER TABLE toonflow.workflow_runs
    ADD COLUMN IF NOT EXISTS resume_count integer NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_workflow_runs_resume
    ON toonflow.workflow_runs (state, resume_count)
    WHERE state = 'running';
