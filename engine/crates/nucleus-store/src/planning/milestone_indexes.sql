CREATE UNIQUE INDEX milestones_create_request ON milestones (project_id, create_request_id)
  WHERE create_request_id IS NOT NULL;

CREATE UNIQUE INDEX milestones_qa_task ON milestones (qa_task_id)
  WHERE qa_task_id IS NOT NULL;
