CREATE INDEX idx_jobs_queue ON jobs(queue_position, created_at) WHERE in_queue = 1;
CREATE INDEX idx_jobs_output_path ON jobs(output_path) WHERE output_path IS NOT NULL;
