-- A database as version 0.1.0 created it. Do not edit: every later version has
-- to open this. When the schema changes, add a file for the new version.
CREATE TABLE projects (
  id TEXT PRIMARY KEY,
  goal TEXT NOT NULL,
  workspace TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE tasks (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id),
  seq INTEGER NOT NULL,
  title TEXT NOT NULL,
  description TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','ready','running','completed','failed')),
  requires_approval INTEGER NOT NULL DEFAULT 0,
  approved_at INTEGER,
  assignee TEXT,
  claim_token TEXT,
  lease_expires_at INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0,
  result TEXT,
  artifacts TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  finished_at INTEGER
);
CREATE INDEX tasks_project ON tasks(project_id, seq);
CREATE INDEX tasks_lease ON tasks(lease_expires_at) WHERE status = 'running';
CREATE TABLE deps (
  task_id TEXT NOT NULL,
  depends_on TEXT NOT NULL,
  PRIMARY KEY (task_id, depends_on)
) WITHOUT ROWID;
CREATE INDEX deps_reverse ON deps(depends_on);
CREATE TABLE events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL,
  task_id TEXT,
  kind TEXT NOT NULL,
  actor TEXT NOT NULL,
  data TEXT NOT NULL,
  at INTEGER NOT NULL
);
CREATE INDEX events_project ON events(project_id, id);
INSERT INTO projects VALUES ('p1','Ship it','/work',1000,2000);
INSERT INTO tasks (id,project_id,seq,title,description,status,claim_token,attempts,result,artifacts,created_at)
VALUES ('p1.a','p1',1,'Build','Run the build','completed','tok',1,'built v1','["out.zip"]',1000),
       ('p1.b','p1',2,'Deploy','','ready',NULL,0,NULL,'[]',1000);
INSERT INTO deps VALUES ('p1.b','p1.a');
INSERT INTO events (project_id,task_id,kind,actor,data,at) VALUES ('p1',NULL,'project_created','t','{"goal":"Ship it"}',1000);
PRAGMA user_version = 1;
