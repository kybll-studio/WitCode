//! `task-groups` service: sidebar grouping persisted in `tasks-index`.
//!
//! Mirrors `packages/services/src/task-groups/index.ts` + `repository.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use witcode_storage::sqlite::project_identity::{
    remote_host_id_from_workspace_identity, resolve_workspace_key,
};

use crate::db::{sql_error, write_transaction, SharedDb};
use crate::error::{plain, ProjectResult};
use crate::hub::ChangeHub;
use crate::project_repo::{group_task_key, now_ms, ProjectRepository};
use crate::wire::{
    expect_object, invalid_input, reject_unknown_fields, required_nonempty_string, required_string,
};

pub const CRON_DEFAULT_GROUP_ID: &str = "witcode-default-group-cron";
pub const OFF_PEAK_DEFAULT_GROUP_ID: &str = "witcode-default-group-off-peak";
const TASK_GROUP_COLORS: [&str; 7] = ["gray", "red", "orange", "yellow", "green", "blue", "purple"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGroup {
    pub id: String,
    pub title: String,
    pub color: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGroupMember {
    pub group_id: String,
    pub workspace_key: String,
    pub task_id: String,
    pub sort_order: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGroupOrderEntry {
    #[serde(rename = "type")]
    pub node_type: String,
    pub key: String,
    pub sort_order: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskGroupStructure {
    pub groups: Vec<TaskGroup>,
    pub members: Vec<TaskGroupMember>,
    pub order: Vec<TaskGroupOrderEntry>,
}

#[derive(Debug, Clone)]
pub struct GroupTaskRef {
    pub host_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
}

#[derive(Debug, Clone)]
pub struct GroupTaskFact {
    pub host_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
    pub cron_automation_id: Option<String>,
    pub off_peak_task_id: Option<String>,
    pub created_at: i64,
    pub archived: bool,
    pub deleted: bool,
}

impl GroupTaskFact {
    fn as_ref(&self) -> GroupTaskRef {
        GroupTaskRef {
            host_id: self.host_id.clone(),
            workspace_path: self.workspace_path.clone(),
            workspace_identity: self.workspace_identity.clone(),
            task_id: self.task_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OrderedNode {
    node_type: String,
    key: String,
}

impl OrderedNode {
    fn group(id: &str) -> Self {
        Self {
            node_type: "group".to_owned(),
            key: id.to_owned(),
        }
    }

    fn task(workspace_key: &str, task_id: &str) -> Self {
        Self {
            node_type: "task".to_owned(),
            key: group_task_key(workspace_key, task_id),
        }
    }
}

#[derive(Debug, Clone)]
struct GroupNodeInput {
    node_type: String,
    group_id: Option<String>,
    task: Option<GroupTaskRef>,
}

#[derive(Debug, Clone)]
struct AnchorInput {
    node: GroupNodeInput,
    side: String,
}

#[derive(Debug, Clone)]
struct MoveInput {
    node: GroupNodeInput,
    source_group_id: Option<String>,
    group_id: Option<String>,
    anchor: Option<AnchorInput>,
}

struct Admission {
    system_kind: Option<String>,
    user_organized: i64,
    creation_id: Option<String>,
}

struct TaskGroupRepository<'a> {
    conn: &'a Connection,
    now: i64,
}

impl<'a> TaskGroupRepository<'a> {
    fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            now: now_ms(),
        }
    }

    fn read(&self) -> ProjectResult<TaskGroupStructure> {
        let mut groups_stmt = self
            .conn
            .prepare("SELECT group_id,title,coalesce(color,'gray'),created_at,updated_at FROM task_groups ORDER BY created_at,group_id")
            .map_err(sql_error)?;
        let groups = groups_stmt
            .query_map([], |row| {
                Ok(TaskGroup {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    color: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        let mut members_stmt = self
            .conn
            .prepare("SELECT group_id,workspace_key,task_id,coalesce(sort_order,-added_at) AS sort_order FROM task_group_members ORDER BY sort_order,workspace_key,task_id")
            .map_err(sql_error)?;
        let members = members_stmt
            .query_map([], |row| {
                Ok(TaskGroupMember {
                    group_id: row.get(0)?,
                    workspace_key: row.get(1)?,
                    task_id: row.get(2)?,
                    sort_order: row.get(3)?,
                })
            })
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        let mut order_stmt = self
            .conn
            .prepare("SELECT node_type,node_key,sort_order FROM task_group_view_node_orders ORDER BY sort_order,node_type,node_key")
            .map_err(sql_error)?;
        let order = order_stmt
            .query_map([], |row| {
                Ok(TaskGroupOrderEntry {
                    node_type: row.get(0)?,
                    key: row.get(1)?,
                    sort_order: row.get(2)?,
                })
            })
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        Ok(TaskGroupStructure {
            groups,
            members,
            order,
        })
    }

    fn has_group(&self, id: &str) -> ProjectResult<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM task_groups WHERE group_id=?",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        Ok(found.is_some())
    }

    fn parent(&self, workspace_key: &str, task_id: &str) -> ProjectResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT group_id FROM task_group_members WHERE workspace_key=? AND task_id=?",
                params![workspace_key, task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_error)
    }

    fn children(&self, group_id: Option<&str>) -> ProjectResult<Vec<OrderedNode>> {
        let structure = self.read()?;
        if let Some(group_id) = group_id {
            return Ok(structure
                .members
                .iter()
                .filter(|member| member.group_id == group_id)
                .map(|member| OrderedNode::task(&member.workspace_key, &member.task_id))
                .collect());
        }
        let members: HashSet<String> = structure
            .members
            .iter()
            .map(|member| group_task_key(&member.workspace_key, &member.task_id))
            .collect();
        let groups: HashSet<&str> = structure
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect();
        let mut nodes: Vec<OrderedNode> = structure
            .order
            .iter()
            .filter(|node| {
                if node.node_type == "group" {
                    groups.contains(node.key.as_str())
                } else {
                    !members.contains(&node.key)
                }
            })
            .map(|node| OrderedNode {
                node_type: node.node_type.clone(),
                key: node.key.clone(),
            })
            .collect();
        let ordered_groups: HashSet<String> = nodes
            .iter()
            .filter(|node| node.node_type == "group")
            .map(|node| node.key.clone())
            .collect();
        for group in &structure.groups {
            if !ordered_groups.contains(&group.id) {
                nodes.push(OrderedNode::group(&group.id));
            }
        }
        Ok(nodes)
    }

    fn write_order(&self, nodes: &[OrderedNode], group_id: Option<&str>) -> ProjectResult<()> {
        for (position, node) in nodes.iter().enumerate() {
            if let Some(group_id) = group_id {
                let parts: Vec<Json> = serde_json::from_str(&node.key)
                    .unwrap_or_else(|_| vec![Json::Null, Json::Null]);
                let workspace_key = parts
                    .first()
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let task_id = parts
                    .get(1)
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.conn
                    .execute(
                        "UPDATE task_group_members SET sort_order=?,updated_at=? WHERE group_id=? AND workspace_key=? AND task_id=?",
                        params![position as i64, self.now, group_id, workspace_key, task_id],
                    )
                    .map_err(sql_error)?;
            } else {
                self.conn
                    .execute(
                        "INSERT INTO task_group_view_node_orders(node_type,node_key,sort_order,created_at,updated_at) VALUES(?,?,?,?,?) ON CONFLICT(node_type,node_key) DO UPDATE SET sort_order=excluded.sort_order,updated_at=excluded.updated_at",
                        params![
                            node.node_type,
                            node.key,
                            position as i64,
                            self.now,
                            self.now
                        ],
                    )
                    .map_err(sql_error)?;
            }
        }
        Ok(())
    }

    fn save(
        &self,
        id: Option<&str>,
        title: Option<&str>,
        color: Option<&str>,
    ) -> ProjectResult<TaskGroup> {
        let previous = match id {
            Some(id) => {
                let group = self.read()?.groups.into_iter().find(|group| group.id == id);
                if group.is_none() {
                    return Err(plain("task-group.not-found"));
                }
                group
            }
            None => None,
        };
        let now = self.now;
        let group = TaskGroup {
            id: previous
                .as_ref()
                .map(|group| group.id.clone())
                .unwrap_or_else(crate::wire::new_uuid),
            title: title
                .map(str::trim)
                .map(ToOwned::to_owned)
                .or_else(|| previous.as_ref().map(|group| group.title.clone()))
                .unwrap_or_else(|| "New group".to_owned()),
            color: color
                .map(ToOwned::to_owned)
                .or_else(|| previous.as_ref().map(|group| group.color.clone()))
                .unwrap_or_else(|| "gray".to_owned()),
            created_at: previous
                .as_ref()
                .map(|group| group.created_at)
                .unwrap_or(now),
            updated_at: now,
        };
        if group.title.is_empty() {
            return Err(plain("task-group.title-required"));
        }
        self.conn
            .execute(
                "INSERT INTO task_groups(group_id,title,color,created_at,updated_at) VALUES(?,?,?,?,?) ON CONFLICT(group_id) DO UPDATE SET title=excluded.title,color=excluded.color,updated_at=excluded.updated_at",
                params![
                    group.id,
                    group.title,
                    group.color,
                    group.created_at,
                    group.updated_at
                ],
            )
            .map_err(sql_error)?;
        if previous.is_none() {
            let mut nodes = vec![OrderedNode::group(&group.id)];
            for node in self.children(None)? {
                if node.key != group.id {
                    nodes.push(node);
                }
            }
            self.write_order(&nodes, None)?;
        }
        Ok(group)
    }

    fn mark_organized(&self, workspace_key: &str, task_id: &str) -> ProjectResult<()> {
        self.conn
            .execute(
                "INSERT INTO task_group_admissions(workspace_key,task_id,user_organized) VALUES(?,?,1) ON CONFLICT(workspace_key,task_id) DO UPDATE SET user_organized=1",
                params![workspace_key, task_id],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    fn ungroup(&self, id: &str) -> ProjectResult<()> {
        if !self.has_group(id)? {
            return Ok(());
        }
        let members = self.children(Some(id))?;
        let mut root: Vec<OrderedNode> = Vec::new();
        for node in self.children(None)? {
            if node.node_type == "group" && node.key == id {
                root.extend(members.iter().cloned());
            } else {
                root.push(node);
            }
        }
        for member in &members {
            let parts: Vec<String> = serde_json::from_str(&member.key)
                .unwrap_or_else(|_| vec![String::new(), String::new()]);
            if let (Some(workspace_key), Some(task_id)) = (parts.first(), parts.get(1)) {
                self.mark_organized(workspace_key, task_id)?;
            }
        }
        self.conn
            .execute(
                "DELETE FROM task_group_members WHERE group_id=?",
                params![id],
            )
            .map_err(sql_error)?;
        self.conn
            .execute("DELETE FROM task_groups WHERE group_id=?", params![id])
            .map_err(sql_error)?;
        self.conn
            .execute(
                "DELETE FROM task_group_view_node_orders WHERE node_type='group' AND node_key=?",
                params![id],
            )
            .map_err(sql_error)?;
        self.write_order(&root, None)?;
        Ok(())
    }

    fn node_key(&self, node: &GroupNodeInput) -> ProjectResult<OrderedNode> {
        if node.node_type == "group" {
            let group_id = node
                .group_id
                .clone()
                .ok_or_else(|| invalid_input("group node requires groupId"))?;
            Ok(OrderedNode::group(&group_id))
        } else {
            let task = node
                .task
                .as_ref()
                .ok_or_else(|| invalid_input("task node requires task"))?;
            let workspace_key =
                resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref());
            Ok(OrderedNode::task(&workspace_key, &task.task_id))
        }
    }

    fn move_node(&self, input: &MoveInput) -> ProjectResult<()> {
        self.move_inside(input, true)
    }

    fn move_inside(&self, input: &MoveInput, manual: bool) -> ProjectResult<()> {
        let node = self.node_key(&input.node)?;
        let (workspace_key, task_id) = match &input.node.task {
            Some(task) if input.node.node_type == "task" => (
                resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref()),
                task.task_id.clone(),
            ),
            _ => (String::new(), String::new()),
        };
        let parent = if input.node.node_type == "task" {
            self.parent(&workspace_key, &task_id)?
        } else {
            None
        };
        if parent != input.source_group_id {
            return Err(plain("task-group.stale-source"));
        }
        if input.node.node_type == "group" {
            let group_id = input
                .node
                .group_id
                .as_deref()
                .ok_or_else(|| invalid_input("group node requires groupId"))?;
            if input.group_id.is_some() || !self.has_group(group_id)? {
                return Err(plain("task-group.invalid-group"));
            }
        }
        if let Some(group_id) = input.group_id.as_deref() {
            if !self.has_group(group_id)? {
                return Err(plain("task-group.not-found"));
            }
        }
        let mut destination: Vec<OrderedNode> = self
            .children(input.group_id.as_deref())?
            .into_iter()
            .filter(|candidate| candidate != &node)
            .collect();
        let anchor_key = match &input.anchor {
            Some(anchor) => Some(self.node_key(&anchor.node)?),
            None => None,
        };
        let index = match &anchor_key {
            Some(anchor) => destination
                .iter()
                .position(|candidate| candidate == anchor)
                .map(|index| index as i64)
                .unwrap_or(-1),
            None => 0,
        };
        if index < 0 {
            return Err(plain("task-group.stale-anchor"));
        }
        let insert_at = if input
            .anchor
            .as_ref()
            .is_some_and(|anchor| anchor.side == "after")
        {
            index + 1
        } else {
            index
        } as usize;
        destination.insert(insert_at.min(destination.len()), node);
        if input.node.node_type == "task" {
            if manual {
                self.mark_organized(&workspace_key, &task_id)?;
            }
            self.conn
                .execute(
                    "DELETE FROM task_group_members WHERE workspace_key=? AND task_id=?",
                    params![workspace_key, task_id],
                )
                .map_err(sql_error)?;
            if let Some(group_id) = input.group_id.as_deref() {
                let task = input
                    .node
                    .task
                    .as_ref()
                    .ok_or_else(|| invalid_input("task node requires task"))?;
                self.conn
                    .execute(
                        "INSERT INTO task_group_members(group_id,workspace_key,workspace_path,workspace_identity,task_id,sort_order,added_at,created_at,updated_at) VALUES(?,?,?,?,?,0,?,?,?)",
                        params![
                            group_id,
                            workspace_key,
                            task.workspace_path,
                            task.workspace_identity,
                            task_id,
                            self.now,
                            self.now,
                            self.now
                        ],
                    )
                    .map_err(sql_error)?;
            }
        }
        self.write_order(&destination, input.group_id.as_deref())?;
        Ok(())
    }

    fn admit(&self, tasks: &[GroupTaskFact], placement: Option<&Placement>) -> ProjectResult<()> {
        let mut sorted: Vec<&GroupTaskFact> = tasks.iter().collect();
        sorted.sort_by_key(|task| task.created_at);
        for task in sorted {
            let task_ref = task.as_ref();
            let workspace_key =
                resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref());
            let key = group_task_key(&workspace_key, &task.task_id);
            if task.deleted {
                self.conn
                    .execute(
                        "DELETE FROM task_group_members WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task.task_id],
                    )
                    .map_err(sql_error)?;
                self.conn
                    .execute(
                        "DELETE FROM task_group_view_node_orders WHERE node_type='task' AND node_key=?",
                        params![key],
                    )
                    .map_err(sql_error)?;
                self.mark_organized(&workspace_key, &task.task_id)?;
                continue;
            }
            let mut admission: Option<Admission> = self
                .conn
                .query_row(
                    "SELECT system_kind,user_organized,creation_id FROM task_group_admissions WHERE workspace_key=? AND task_id=?",
                    params![workspace_key, task.task_id],
                    |row| {
                        Ok(Admission {
                            system_kind: row.get(0)?,
                            user_organized: row.get(1)?,
                            creation_id: row.get(2)?,
                        })
                    },
                )
                .optional()
                .map_err(sql_error)?;
            if admission.is_none() {
                let legacy = self.parent(&workspace_key, &task.task_id)?.is_some()
                    || self
                        .conn
                        .query_row(
                            "SELECT 1 FROM task_group_view_node_orders WHERE node_type='task' AND node_key=?",
                            params![key],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()
                        .map_err(sql_error)?
                        .is_some();
                let organized = if legacy { 1 } else { 0 };
                self.conn
                    .execute(
                        "INSERT INTO task_group_admissions(workspace_key,task_id,user_organized) VALUES(?,?,?)",
                        params![workspace_key, task.task_id, organized],
                    )
                    .map_err(sql_error)?;
                admission = Some(Admission {
                    system_kind: None,
                    user_organized: organized,
                    creation_id: None,
                });
                if !legacy {
                    let order: i64 = self
                        .conn
                        .query_row(
                            "SELECT coalesce(min(sort_order),0)-1 FROM task_group_view_node_orders",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(sql_error)?;
                    self.conn
                        .execute(
                            "INSERT INTO task_group_view_node_orders(node_type,node_key,sort_order,created_at,updated_at) VALUES('task',?,?,?,?)",
                            params![key, order, self.now, self.now],
                        )
                        .map_err(sql_error)?;
                }
            }
            let mut admission = admission.expect("admission inserted");
            let system_kind = if nonempty(&task.cron_automation_id) {
                Some("cron")
            } else if nonempty(&task.off_peak_task_id) {
                Some("off-peak")
            } else {
                None
            };
            if let Some(system_kind) = system_kind {
                if admission.system_kind.is_none() {
                    self.conn
                        .execute(
                            "UPDATE task_group_admissions SET system_kind=? WHERE workspace_key=? AND task_id=?",
                            params![system_kind, workspace_key, task.task_id],
                        )
                        .map_err(sql_error)?;
                    if admission.user_organized == 0
                        && !task.archived
                        && self.parent(&workspace_key, &task.task_id)?.is_none()
                    {
                        let id = if system_kind == "cron" {
                            CRON_DEFAULT_GROUP_ID
                        } else {
                            OFF_PEAK_DEFAULT_GROUP_ID
                        };
                        if !self.has_group(id)? {
                            let color = if system_kind == "cron" {
                                "blue"
                            } else {
                                "purple"
                            };
                            self.conn
                                .execute(
                                    "INSERT INTO task_groups(group_id,title,color,created_at,updated_at) VALUES(?,?,?,?,?)",
                                    params![id, system_kind, color, self.now, self.now],
                                )
                                .map_err(sql_error)?;
                            let mut nodes = vec![OrderedNode::group(id)];
                            for node in self.children(None)? {
                                if node.key != id {
                                    nodes.push(node);
                                }
                            }
                            self.write_order(&nodes, None)?;
                        }
                        let move_input = MoveInput {
                            node: GroupNodeInput {
                                node_type: "task".to_owned(),
                                group_id: None,
                                task: Some(task_ref.clone()),
                            },
                            source_group_id: None,
                            group_id: Some(id.to_owned()),
                            anchor: None,
                        };
                        self.move_inside(&move_input, false)?;
                    }
                }
            }
            if let Some(placement) = placement {
                if task_group_key(
                    &placement.task.workspace_path,
                    placement.task.workspace_identity.as_deref(),
                    &placement.task.task_id,
                ) == key
                    && admission.creation_id.is_none()
                {
                    if admission.user_organized == 0 {
                        let group_id = match placement.group_id.as_deref() {
                            Some(candidate) if self.has_group(candidate)? => {
                                Some(candidate.to_owned())
                            }
                            _ => None,
                        };
                        let move_input = MoveInput {
                            node: GroupNodeInput {
                                node_type: "task".to_owned(),
                                group_id: None,
                                task: Some(task_ref.clone()),
                            },
                            source_group_id: self.parent(&workspace_key, &task.task_id)?,
                            group_id,
                            anchor: None,
                        };
                        self.move_inside(&move_input, true)?;
                    }
                    self.conn
                        .execute(
                            "UPDATE task_group_admissions SET creation_id=? WHERE workspace_key=? AND task_id=?",
                            params![placement.creation_id, workspace_key, task.task_id],
                        )
                        .map_err(sql_error)?;
                    admission.creation_id = Some(placement.creation_id.clone());
                }
            }
            let _ = admission.creation_id;
        }
        Ok(())
    }
}

fn task_group_key(workspace_path: &str, workspace_identity: Option<&str>, task_id: &str) -> String {
    let workspace_key = resolve_workspace_key(workspace_path, workspace_identity);
    group_task_key(&workspace_key, task_id)
}

fn nonempty(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.is_empty())
}

#[derive(Debug, Clone)]
struct Placement {
    task: GroupTaskRef,
    group_id: Option<String>,
    creation_id: String,
}

pub struct TaskGroupService {
    db: Arc<SharedDb>,
    repo: Arc<ProjectRepository>,
    changes: Arc<ChangeHub>,
}

impl TaskGroupService {
    pub fn new(db: Arc<SharedDb>, repo: Arc<ProjectRepository>, changes: Arc<ChangeHub>) -> Self {
        Self { db, repo, changes }
    }

    /// Creates a task-group service sharing an existing project service's database/hub.
    pub fn with_project_service(project: &crate::project_service::ProjectService) -> Self {
        Self::new(
            Arc::clone(project.shared_db()),
            Arc::clone(project.repository()),
            Arc::clone(project.change_hub()),
        )
    }

    /// Opens the tasks index database under `paths` and creates a standalone service.
    pub fn from_paths(paths: witcode_storage::paths::WitcodePaths) -> ProjectResult<Self> {
        let db = Arc::new(SharedDb::open(&paths)?);
        let repo = Arc::new(ProjectRepository::new(Arc::clone(&db), "local"));
        let changes = ChangeHub::new();
        Ok(Self::new(db, repo, changes))
    }

    pub fn read(&self) -> ProjectResult<TaskGroupStructure> {
        self.db.with(|conn| TaskGroupRepository::new(conn).read())
    }

    pub fn save(&self, input: &Json) -> ProjectResult<TaskGroup> {
        let object = input
            .as_object()
            .ok_or_else(|| invalid_input("save input must be an object"))?;
        reject_unknown_fields(object, &["id", "title", "color"], "task-group.save")?;
        let id = match object.get("id") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
            Some(_) => return Err(invalid_input("id must be a non-empty string")),
        };
        let title = match object.get("title") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Err(plain("task-group.title-required"));
                }
                if trimmed.chars().count() > 200 {
                    return Err(invalid_input("title must be at most 200 characters"));
                }
                Some(trimmed.to_owned())
            }
            Some(_) => return Err(invalid_input("title must be a string")),
        };
        let color = match object.get("color") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) if TASK_GROUP_COLORS.contains(&text.as_str()) => {
                Some(text.clone())
            }
            Some(_) => return Err(invalid_input("color is not a valid TaskGroupColor")),
        };
        let result = self.db.with(|conn| {
            write_transaction(conn, |conn| {
                TaskGroupRepository::new(conn).save(
                    id.as_deref(),
                    title.as_deref(),
                    color.as_deref(),
                )
            })
        })?;
        self.changes.notify_task_groups();
        Ok(result)
    }

    pub fn ungroup(&self, id: &Json) -> ProjectResult<()> {
        let id = id
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| invalid_input("id must be a non-empty string"))?;
        self.db.with(|conn| {
            write_transaction(conn, |conn| TaskGroupRepository::new(conn).ungroup(id))
        })?;
        self.changes.notify_task_groups();
        Ok(())
    }

    pub fn move_node(&self, input: &Json) -> ProjectResult<()> {
        let parsed = parse_move_input(input)?;
        let mut refs: Vec<GroupTaskRef> = Vec::new();
        if let Some(task) = &parsed.node.task {
            if parsed.node.node_type == "task" {
                refs.push(task.clone());
            }
        }
        if let Some(anchor) = &parsed.anchor {
            if anchor.node.node_type == "task" {
                if let Some(task) = &anchor.node.task {
                    refs.push(task.clone());
                }
            }
        }
        let facts = self.resolve_tasks(&refs)?;
        if facts.len() != refs.len()
            || refs.iter().any(|request| {
                !facts.iter().any(|fact| {
                    task_group_key(
                        &fact.workspace_path,
                        fact.workspace_identity.as_deref(),
                        &fact.task_id,
                    ) == task_group_key(
                        &request.workspace_path,
                        request.workspace_identity.as_deref(),
                        &request.task_id,
                    ) && fact.host_id == request.host_id
                        && fact.workspace_path == request.workspace_path
                        && !fact.deleted
                        && !fact.archived
                })
            })
        {
            return Err(plain("task-group.task-unavailable"));
        }
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                TaskGroupRepository::new(conn).move_node(&parsed)
            })
        })?;
        self.changes.notify_task_groups();
        Ok(())
    }

    pub fn admit(&self, input: &Json) -> ProjectResult<()> {
        let object = expect_object(input, "admit input")?;
        reject_unknown_fields(object, &["tasks", "placement"], "task-group.admit")?;
        let tasks_value = object
            .get("tasks")
            .ok_or_else(|| invalid_input("tasks is required"))?;
        let tasks_array = tasks_value
            .as_array()
            .ok_or_else(|| invalid_input("tasks must be an array"))?;
        if tasks_array.len() > 10_000 {
            return Err(invalid_input("tasks must contain at most 10000 items"));
        }
        let mut refs = Vec::with_capacity(tasks_array.len());
        for item in tasks_array {
            refs.push(parse_group_task_ref(item, "task-group.admit.tasks")?);
        }
        let placement = match object.get("placement") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let placement_object = expect_object(value, "placement")?;
                reject_unknown_fields(
                    placement_object,
                    &["task", "groupId", "creationId"],
                    "task-group.admit.placement",
                )?;
                let task = parse_group_task_ref(
                    placement_object
                        .get("task")
                        .ok_or_else(|| invalid_input("placement.task is required"))?,
                    "placement.task",
                )?;
                let group_id = match placement_object.get("groupId") {
                    None | Some(Json::Null) => None,
                    Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
                    Some(_) => {
                        return Err(invalid_input(
                            "placement.groupId must be a non-empty string or null",
                        ))
                    }
                };
                let creation_id =
                    required_nonempty_string(placement_object, "creationId", "placement")?;
                Some(Placement {
                    task,
                    group_id,
                    creation_id,
                })
            }
        };
        let facts = self.resolve_tasks(&refs)?;
        if let Some(placement) = &placement {
            let found = facts.iter().any(|task| {
                task_group_key(
                    &task.workspace_path,
                    task.workspace_identity.as_deref(),
                    &task.task_id,
                ) == task_group_key(
                    &placement.task.workspace_path,
                    placement.task.workspace_identity.as_deref(),
                    &placement.task.task_id,
                ) && task.host_id == placement.task.host_id
                    && task.workspace_path == placement.task.workspace_path
                    && !task.deleted
            });
            if !found {
                return Err(plain("task-group.created-task-unavailable"));
            }
        }
        let changed = self.db.with(|conn| {
            let before: i64 = conn
                .query_row("SELECT total_changes()", [], |row| row.get(0))
                .map_err(sql_error)?;
            write_transaction(conn, |conn| {
                TaskGroupRepository::new(conn).admit(&facts, placement.as_ref())
            })?;
            let after: i64 = conn
                .query_row("SELECT total_changes()", [], |row| row.get(0))
                .map_err(sql_error)?;
            Ok(after != before)
        })?;
        if changed {
            self.changes.notify_task_groups();
        }
        Ok(())
    }

    fn resolve_tasks(&self, refs: &[GroupTaskRef]) -> ProjectResult<Vec<GroupTaskFact>> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let tree = self.repo.read_tree(true, true, true)?;
        let mut facts: HashMap<String, GroupTaskFact> = HashMap::new();
        for task in &tree.tasks {
            if let Some(fact) = fact_from_task_json(task, false) {
                facts.insert(
                    task_group_key(
                        &fact.workspace_path,
                        fact.workspace_identity.as_deref(),
                        &fact.task_id,
                    ),
                    fact,
                );
            }
        }
        if let Some(deleted_tasks) = &tree.deleted_tasks {
            for deleted in deleted_tasks {
                let path = deleted.workspace_path.clone();
                let fact = GroupTaskFact {
                    host_id: deleted.host_id.clone(),
                    workspace_path: path.clone(),
                    workspace_identity: deleted.workspace_identity.clone(),
                    task_id: deleted.task_id.clone(),
                    cron_automation_id: None,
                    off_peak_task_id: None,
                    created_at: 0,
                    archived: false,
                    deleted: true,
                };
                facts
                    .entry(task_group_key(
                        &path,
                        deleted.workspace_identity.as_deref(),
                        &deleted.task_id,
                    ))
                    .or_insert(fact);
            }
        }
        let mut results = Vec::new();
        for request in refs {
            let key = task_group_key(
                &request.workspace_path,
                request.workspace_identity.as_deref(),
                &request.task_id,
            );
            let Some(fact) = facts.get(&key) else {
                continue;
            };
            if fact.host_id != request.host_id || fact.workspace_path != request.workspace_path {
                continue;
            }
            let mut merged = fact.clone();
            merged.host_id = request.host_id.clone();
            merged.workspace_path = request.workspace_path.clone();
            if request.workspace_identity.is_some() {
                merged.workspace_identity = request.workspace_identity.clone();
            }
            merged.task_id = request.task_id.clone();
            results.push(merged);
        }
        Ok(results)
    }
}

fn fact_from_task_json(task: &Json, deleted: bool) -> Option<GroupTaskFact> {
    let object = task.as_object()?;
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
    };
    Some(GroupTaskFact {
        host_id: string("hostId").unwrap_or_else(|| "local".to_owned()),
        workspace_path: string("workspacePath")?,
        workspace_identity: string("workspaceIdentity"),
        task_id: string("taskId")?,
        cron_automation_id: string("cronAutomationId"),
        off_peak_task_id: string("offPeakTaskId"),
        created_at: object.get("createdAt").and_then(Json::as_i64).unwrap_or(0),
        archived: object
            .get("archived")
            .and_then(Json::as_bool)
            .unwrap_or(false),
        deleted: deleted
            || object
                .get("deleted")
                .and_then(Json::as_bool)
                .unwrap_or(false),
    })
}

fn parse_group_task_ref(value: &Json, context: &str) -> ProjectResult<GroupTaskRef> {
    let object = expect_object(value, context)?;
    reject_unknown_fields(
        object,
        &["hostId", "workspacePath", "workspaceIdentity", "taskId"],
        context,
    )?;
    let host_id = required_nonempty_string(object, "hostId", context)?;
    let workspace_path = required_nonempty_string(object, "workspacePath", context)?;
    let workspace_identity = match object.get("workspaceIdentity") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Some(_) => {
            return Err(invalid_input(format!(
                "workspaceIdentity must be a non-empty string ({context})"
            )))
        }
    };
    let task_id = required_nonempty_string(object, "taskId", context)?;
    let derived_host =
        remote_host_id_from_workspace_identity(workspace_identity.as_deref().unwrap_or(""))
            .unwrap_or_else(|| "local".to_owned());
    if derived_host != host_id {
        return Err(plain("task-group.host-identity-mismatch"));
    }
    Ok(GroupTaskRef {
        host_id,
        workspace_path,
        workspace_identity,
        task_id,
    })
}

fn parse_group_node(value: &Json, context: &str) -> ProjectResult<GroupNodeInput> {
    let object = expect_object(value, context)?;
    let node_type = required_string(object, "type", context)?;
    match node_type.as_str() {
        "group" => {
            reject_unknown_fields(object, &["type", "groupId"], context)?;
            let group_id = required_nonempty_string(object, "groupId", context)?;
            Ok(GroupNodeInput {
                node_type,
                group_id: Some(group_id),
                task: None,
            })
        }
        "task" => {
            reject_unknown_fields(object, &["type", "task"], context)?;
            let task = parse_group_task_ref(
                object
                    .get("task")
                    .ok_or_else(|| invalid_input("node.task is required"))?,
                context,
            )?;
            Ok(GroupNodeInput {
                node_type,
                group_id: None,
                task: Some(task),
            })
        }
        _ => Err(invalid_input(format!("Invalid node type ({context})"))),
    }
}

fn parse_move_input(input: &Json) -> ProjectResult<MoveInput> {
    let object = expect_object(input, "move input")?;
    reject_unknown_fields(
        object,
        &["node", "sourceGroupId", "groupId", "anchor"],
        "task-group.move",
    )?;
    let node = parse_group_node(
        object
            .get("node")
            .ok_or_else(|| invalid_input("node is required"))?,
        "move.node",
    )?;
    let source_group_id = parse_nullable_id(object, "sourceGroupId", true)?;
    let group_id = parse_nullable_id(object, "groupId", true)?;
    let anchor = match object.get("anchor") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let anchor_object = expect_object(value, "anchor")?;
            reject_unknown_fields(anchor_object, &["node", "side"], "anchor")?;
            let anchor_node = parse_group_node(
                anchor_object
                    .get("node")
                    .ok_or_else(|| invalid_input("anchor.node is required"))?,
                "anchor.node",
            )?;
            let side = required_string(anchor_object, "side", "anchor")?;
            if side != "before" && side != "after" {
                return Err(invalid_input("anchor.side must be before or after"));
            }
            Some(AnchorInput {
                node: anchor_node,
                side,
            })
        }
    };
    Ok(MoveInput {
        node,
        source_group_id,
        group_id,
        anchor,
    })
}

fn parse_nullable_id(
    object: &Map<String, Json>,
    key: &str,
    _nullable: bool,
) -> ProjectResult<Option<String>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(invalid_input(format!(
            "{key} must be a non-empty string or null"
        ))),
    }
}
