//! SQLite state. One file, `~/.flintvm/state.db`, holding VM records, snapshots
//! and images. All access is synchronous under a mutex; the daemon never awaits
//! while holding it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use flint_api::*;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError(format!("state db: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// A workspace's flint-side metadata. The VM itself lives in `vms` under the
/// same name; secret values live in a 0600 file, not here.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceRow {
    pub name: String,
    pub vm_id: String,
    pub image: String,
    pub repo_mode: String,
    pub repo_source: Option<String>,
    pub host_repo: Option<String>,
    pub base_commit: Option<String>,
    pub workdir: String,
    pub mounts: Vec<WorkspaceMount>,
    pub net: String,
    pub env: BTreeMap<String, String>,
    pub secret_names: Vec<String>,
    pub idle_secs: Option<u64>,
    pub created_at_ms: i64,
    pub last_used_at_ms: i64,
    pub state_snapshot: Option<String>,
}

/// A VM record as persisted: the API view plus launch details.
#[derive(Debug, Clone)]
pub struct VmRow {
    pub info: VmInfo,
    /// Extra kernel cmdline appended to the VMM default (init=..., hostname).
    pub cmdline_extra: String,
    /// Recorded post-restore hook / env overrides / fork index for a fork.
    pub on_fork: Option<String>,
    pub fork_env: BTreeMap<String, String>,
    pub fork_index: Option<u32>,
}

pub struct StateStore {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS vms (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    image TEXT NOT NULL,
    state TEXT NOT NULL,
    cpus INTEGER NOT NULL,
    mem_mib INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    started_at_ms INTEGER,
    stopped_at_ms INTEGER,
    pid INTEGER,
    exit_code INTEGER,
    boot_ms INTEGER,
    parent TEXT,
    labels TEXT NOT NULL DEFAULT '{}',
    env TEXT NOT NULL DEFAULT '{}',
    ports TEXT NOT NULL DEFAULT '[]',
    cmd TEXT NOT NULL DEFAULT '[]',
    exposed_ports TEXT NOT NULL DEFAULT '[]',
    service_spec TEXT,
    service TEXT,
    kernel TEXT NOT NULL,
    rootfs TEXT NOT NULL,
    vm_dir TEXT NOT NULL,
    console_log TEXT NOT NULL,
    vmm_log TEXT NOT NULL DEFAULT '',
    workdir TEXT,
    user TEXT,
    net TEXT,
    network TEXT,
    network_ip TEXT,
    aliases TEXT NOT NULL DEFAULT '[]',
    agent INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    cmdline_extra TEXT NOT NULL DEFAULT '',
    volumes TEXT NOT NULL DEFAULT '[]',
    idle_secs INTEGER,
    paused_reason TEXT,
    lineage TEXT,
    on_fork TEXT,
    fork_env TEXT NOT NULL DEFAULT '{}',
    fork_index INTEGER,
    rng_reseed TEXT,
    disk_gib INTEGER
);
CREATE TABLE IF NOT EXISTS snapshots (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    vm_id TEXT NOT NULL,
    vm_name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    path TEXT NOT NULL,
    kind TEXT NOT NULL,
    parent TEXT,
    size_bytes INTEGER NOT NULL,
    mem_mib INTEGER NOT NULL,
    cpus INTEGER NOT NULL,
    image TEXT NOT NULL,
    net TEXT,
    network TEXT,
    env TEXT NOT NULL DEFAULT '{}',
    workdir TEXT,
    user TEXT,
    cmd TEXT NOT NULL DEFAULT '[]',
    exposed_ports TEXT NOT NULL DEFAULT '[]',
    service_spec TEXT,
    service TEXT,
    labels TEXT NOT NULL DEFAULT '{}',
    agent INTEGER NOT NULL DEFAULT 0,
    volumes TEXT NOT NULL DEFAULT '[]',
    idle_secs INTEGER,
    on_fork TEXT,
    fork_env TEXT NOT NULL DEFAULT '{}',
    disk_gib INTEGER,
    UNIQUE(vm_id, name)
);
CREATE TABLE IF NOT EXISTS workspaces (
    name TEXT PRIMARY KEY,
    vm_id TEXT NOT NULL,
    image TEXT NOT NULL,
    repo_mode TEXT NOT NULL DEFAULT 'none',
    repo_source TEXT,
    host_repo TEXT,
    base_commit TEXT,
    workdir TEXT NOT NULL DEFAULT '/work',
    mounts TEXT NOT NULL DEFAULT '[]',
    net_policy TEXT NOT NULL DEFAULT 'full',
    env TEXT NOT NULL DEFAULT '{}',
    secret_names TEXT NOT NULL DEFAULT '[]',
    idle_secs INTEGER,
    created_at_ms INTEGER NOT NULL,
    last_used_at_ms INTEGER NOT NULL,
    state_snapshot TEXT
);
CREATE TABLE IF NOT EXISTS images (
    reference TEXT PRIMARY KEY,
    id TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    kernel TEXT NOT NULL,
    rootfs TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    labels TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS networks (
    name TEXT PRIMARY KEY,
    subnet_octet INTEGER NOT NULL UNIQUE,
    created_at_ms INTEGER NOT NULL
);
"#;

impl StateStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError(format!("create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        // Pre-release migration for databases created before snapshots tracked
        // the source agent.
        for sql in [
            "ALTER TABLE snapshots ADD COLUMN agent INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE snapshots ADD COLUMN net TEXT",
            "ALTER TABLE snapshots ADD COLUMN env TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE snapshots ADD COLUMN workdir TEXT",
            "ALTER TABLE snapshots ADD COLUMN user TEXT",
            "ALTER TABLE snapshots ADD COLUMN cmd TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE snapshots ADD COLUMN labels TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE vms ADD COLUMN vmm_log TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE vms ADD COLUMN workdir TEXT",
            "ALTER TABLE vms ADD COLUMN user TEXT",
            "ALTER TABLE vms ADD COLUMN net TEXT",
            "ALTER TABLE vms ADD COLUMN last_error TEXT",
            "ALTER TABLE vms ADD COLUMN volumes TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE snapshots ADD COLUMN volumes TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE vms ADD COLUMN idle_secs INTEGER",
            "ALTER TABLE vms ADD COLUMN paused_reason TEXT",
            "ALTER TABLE snapshots ADD COLUMN idle_secs INTEGER",
            "ALTER TABLE vms ADD COLUMN exposed_ports TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE vms ADD COLUMN service_spec TEXT",
            "ALTER TABLE vms ADD COLUMN service TEXT",
            "ALTER TABLE snapshots ADD COLUMN exposed_ports TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE snapshots ADD COLUMN service_spec TEXT",
            "ALTER TABLE snapshots ADD COLUMN service TEXT",
            "ALTER TABLE vms ADD COLUMN network TEXT",
            "ALTER TABLE vms ADD COLUMN network_ip TEXT",
            "ALTER TABLE vms ADD COLUMN aliases TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE snapshots ADD COLUMN network TEXT",
            "ALTER TABLE vms ADD COLUMN lineage TEXT",
            "ALTER TABLE snapshots ADD COLUMN on_fork TEXT",
            "ALTER TABLE snapshots ADD COLUMN fork_env TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE vms ADD COLUMN on_fork TEXT",
            "ALTER TABLE vms ADD COLUMN fork_env TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE vms ADD COLUMN fork_index INTEGER",
            "ALTER TABLE vms ADD COLUMN rng_reseed TEXT",
            "ALTER TABLE vms ADD COLUMN disk_gib INTEGER",
            "ALTER TABLE snapshots ADD COLUMN disk_gib INTEGER",
        ] {
            let _ = conn.execute(sql, []);
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn insert_vm(&self, row: &VmRow) -> Result<()> {
        insert_vm_on(&self.conn.lock().unwrap(), row)
    }

    /// Insert a VM and its snapshots in one transaction (cross-store import).
    pub fn insert_vm_with_snapshots(&self, row: &VmRow, snaps: &[SnapshotInfo]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        insert_vm_on(&tx, row)?;
        for s in snaps {
            insert_snapshot_on(&tx, s)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a VM and its snapshot rows in one transaction.
    pub fn delete_vm_with_snapshots(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM snapshots WHERE vm_id=?1", [id])?;
        tx.execute("DELETE FROM vms WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_vm(&self, row: &VmRow) -> Result<()> {
        let i = &row.info;
        self.conn.lock().unwrap().execute(
            "UPDATE vms SET name=?2,image=?3,state=?4,cpus=?5,mem_mib=?6,started_at_ms=?7,
                stopped_at_ms=?8,pid=?9,exit_code=?10,boot_ms=?11,parent=?12,labels=?13,env=?14,
                ports=?15,cmd=?16,exposed_ports=?17,service_spec=?18,service=?19,kernel=?20,
                rootfs=?21,vm_dir=?22,console_log=?23,vmm_log=?24,
                workdir=?25,user=?26,net=?27,agent=?28,last_error=?29,cmdline_extra=?30,
                volumes=?31,idle_secs=?32,paused_reason=?33,lineage=?34,network=?35,
                network_ip=?36,aliases=?37,on_fork=?38,fork_env=?39,fork_index=?40,
                rng_reseed=?41 WHERE id=?1",
            params![
                i.id,
                i.name,
                i.image,
                i.state.as_str(),
                i.cpus,
                i.mem_mib as i64,
                i.started_at_ms,
                i.stopped_at_ms,
                i.pid,
                i.exit_code,
                i.boot_ms.map(|v| v as i64),
                i.parent,
                serde_json::to_string(&i.labels).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&i.env).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&i.ports).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&i.cmd).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&i.exposed_ports).unwrap_or_else(|_| "[]".into()),
                i.service_spec
                    .as_ref()
                    .map(|v| serde_json::to_string(v).unwrap_or_default()),
                i.service
                    .as_ref()
                    .map(|v| serde_json::to_string(v).unwrap_or_default()),
                i.kernel,
                i.rootfs,
                i.vm_dir,
                i.console_log,
                i.vmm_log,
                i.workdir,
                i.user,
                i.net,
                i.agent as i64,
                i.last_error,
                row.cmdline_extra,
                serde_json::to_string(&i.volumes).unwrap_or_else(|_| "[]".into()),
                i.idle_secs.map(|v| v as i64),
                i.paused_reason,
                i.lineage,
                i.network,
                i.network_ip,
                serde_json::to_string(&i.aliases).unwrap_or_else(|_| "[]".into()),
                row.on_fork,
                serde_json::to_string(&row.fork_env).unwrap_or_else(|_| "{}".into()),
                row.fork_index.map(|v| v as i64),
                i.rng_reseed,
            ],
        )?;
        self.conn.lock().unwrap().execute(
            "UPDATE vms SET disk_gib=?2 WHERE id=?1",
            rusqlite::params![i.id, i.disk_gib.map(|v| v as i64)],
        )?;
        Ok(())
    }

    pub fn insert_workspace(&self, w: &WorkspaceRow) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO workspaces (name,vm_id,image,repo_mode,repo_source,host_repo,base_commit,
                workdir,mounts,net_policy,env,secret_names,idle_secs,created_at_ms,last_used_at_ms,
                state_snapshot) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                w.name,
                w.vm_id,
                w.image,
                w.repo_mode,
                w.repo_source,
                w.host_repo,
                w.base_commit,
                w.workdir,
                serde_json::to_string(&w.mounts).unwrap_or_else(|_| "[]".into()),
                w.net,
                serde_json::to_string(&w.env).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&w.secret_names).unwrap_or_else(|_| "[]".into()),
                w.idle_secs.map(|v| v as i64),
                w.created_at_ms,
                w.last_used_at_ms,
                w.state_snapshot,
            ],
        )?;
        Ok(())
    }

    pub fn update_workspace(&self, w: &WorkspaceRow) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE workspaces SET vm_id=?2,image=?3,repo_mode=?4,repo_source=?5,host_repo=?6,
                base_commit=?7,workdir=?8,mounts=?9,net_policy=?10,env=?11,secret_names=?12,
                idle_secs=?13,last_used_at_ms=?14,state_snapshot=?15 WHERE name=?1",
            params![
                w.name,
                w.vm_id,
                w.image,
                w.repo_mode,
                w.repo_source,
                w.host_repo,
                w.base_commit,
                w.workdir,
                serde_json::to_string(&w.mounts).unwrap_or_else(|_| "[]".into()),
                w.net,
                serde_json::to_string(&w.env).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&w.secret_names).unwrap_or_else(|_| "[]".into()),
                w.idle_secs.map(|v| v as i64),
                w.last_used_at_ms,
                w.state_snapshot,
            ],
        )?;
        Ok(())
    }

    fn map_workspace(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRow> {
        let mounts: String = r.get("mounts").unwrap_or_else(|_| "[]".into());
        let env: String = r.get("env").unwrap_or_else(|_| "{}".into());
        let names: String = r.get("secret_names").unwrap_or_else(|_| "[]".into());
        Ok(WorkspaceRow {
            name: r.get("name")?,
            vm_id: r.get("vm_id")?,
            image: r.get("image")?,
            repo_mode: r.get("repo_mode")?,
            repo_source: r.get("repo_source")?,
            host_repo: r.get("host_repo")?,
            base_commit: r.get("base_commit")?,
            workdir: r.get("workdir")?,
            mounts: serde_json::from_str(&mounts).unwrap_or_default(),
            net: r.get("net_policy")?,
            env: serde_json::from_str(&env).unwrap_or_default(),
            secret_names: serde_json::from_str(&names).unwrap_or_default(),
            idle_secs: r
                .get::<_, Option<i64>>("idle_secs")?
                .map(|v| v.max(0) as u64),
            created_at_ms: r.get("created_at_ms")?,
            last_used_at_ms: r.get("last_used_at_ms")?,
            state_snapshot: r.get("state_snapshot")?,
        })
    }

    pub fn get_workspace(&self, name: &str) -> Result<Option<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT * FROM workspaces WHERE name = ?1",
            [name],
            Self::map_workspace,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_workspace_by_vm(&self, vm_id: &str) -> Result<Option<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT * FROM workspaces WHERE vm_id = ?1",
            [vm_id],
            Self::map_workspace,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT * FROM workspaces ORDER BY name")?;
        let rows = stmt.query_map([], Self::map_workspace)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_workspace(&self, name: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM workspaces WHERE name = ?1", [name])?;
        Ok(())
    }

    pub fn touch_workspace(&self, name: &str, at_ms: i64) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE workspaces SET last_used_at_ms = ?2 WHERE name = ?1",
            params![name, at_ms],
        )?;
        Ok(())
    }

    pub fn get_vm(&self, id: &str) -> Result<Option<VmRow>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row("SELECT * FROM vms WHERE id = ?1", [id], map_vm)
            .optional()?;
        Ok(row)
    }

    pub fn get_vm_by_name(&self, name: &str) -> Result<Option<VmRow>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row("SELECT * FROM vms WHERE name = ?1", [name], map_vm)
            .optional()?;
        Ok(row)
    }

    pub fn list_vms(&self) -> Result<Vec<VmRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT * FROM vms ORDER BY created_at_ms ASC")?;
        let rows = stmt.query_map([], map_vm)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn delete_vm(&self, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM vms WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn used_mem_mib(&self) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT COALESCE(SUM(mem_mib),0) FROM vms WHERE state IN ('creating','starting','running','paused')",
        )?;
        let total: i64 = stmt.query_row([], |r| r.get(0))?;
        Ok(total.max(0) as u64)
    }

    // -- snapshots ---------------------------------------------------------

    pub fn insert_snapshot(&self, s: &SnapshotInfo) -> Result<()> {
        insert_snapshot_on(&self.conn.lock().unwrap(), s)
    }

    pub fn get_snapshot(&self, id: &str) -> Result<Option<SnapshotInfo>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row("SELECT * FROM snapshots WHERE id=?1", [id], map_snapshot)
            .optional()?;
        Ok(row)
    }

    pub fn get_snapshot_by_name(&self, vm_id: &str, name: &str) -> Result<Option<SnapshotInfo>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT * FROM snapshots WHERE vm_id=?1 AND name=?2",
                [vm_id, name],
                map_snapshot,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_snapshots(&self, vm: Option<&str>) -> Result<Vec<SnapshotInfo>> {
        let conn = self.conn.lock().unwrap();
        let (sql, arg) = match vm {
            Some(v) => (
                "SELECT * FROM snapshots WHERE vm_id=?1 OR vm_name=?1 ORDER BY created_at_ms DESC",
                Some(v),
            ),
            None => ("SELECT * FROM snapshots ORDER BY created_at_ms DESC", None),
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = match arg {
            Some(a) => stmt
                .query_map([a], map_snapshot)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            None => stmt
                .query_map([], map_snapshot)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    /// Replace a snapshot's labels (plugin adoption stamps the owner).
    pub fn set_snapshot_labels(&self, id: &str, labels: &BTreeMap<String, String>) -> Result<()> {
        let json = serde_json::to_string(labels).unwrap_or_else(|_| "{}".into());
        self.conn.lock().unwrap().execute(
            "UPDATE snapshots SET labels=?1 WHERE id=?2",
            rusqlite::params![json, id],
        )?;
        Ok(())
    }

    pub fn delete_snapshot(&self, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM snapshots WHERE id=?1", [id])?;
        Ok(())
    }

    // -- networks ----------------------------------------------------------

    fn map_network(r: &rusqlite::Row<'_>) -> rusqlite::Result<NetworkInfo> {
        let octet: i64 = r.get("subnet_octet")?;
        Ok(NetworkInfo {
            name: r.get("name")?,
            subnet: flint_net_subnet(octet as u8),
            created_at_ms: r.get("created_at_ms")?,
            vms: Vec::new(),
        })
    }

    pub fn insert_network(&self, name: &str, octet: u8, created_at_ms: i64) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO networks (name,subnet_octet,created_at_ms) VALUES (?1,?2,?3)",
            params![name, octet as i64, created_at_ms],
        )?;
        Ok(())
    }

    pub fn get_network(&self, name: &str) -> Result<Option<NetworkInfo>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT * FROM networks WHERE name=?1",
                [name],
                Self::map_network,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_networks(&self) -> Result<Vec<NetworkInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT * FROM networks ORDER BY name")?;
        let rows = stmt.query_map([], Self::map_network)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn delete_network(&self, name: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM networks WHERE name=?1", [name])?;
        Ok(())
    }

    pub fn network_octet(&self, name: &str) -> Result<Option<u8>> {
        let conn = self.conn.lock().unwrap();
        let row: Option<i64> = conn
            .query_row(
                "SELECT subnet_octet FROM networks WHERE name=?1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(|v| v as u8))
    }

    pub fn next_network_octet(&self) -> Result<Option<u8>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT subnet_octet FROM networks ORDER BY subnet_octet")?;
        let used: Vec<u8> = stmt
            .query_map([], |r| Ok(r.get::<_, i64>(0)? as u8))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for octet in 1..=254u8 {
            if !used.contains(&octet) {
                return Ok(Some(octet));
            }
        }
        Ok(None)
    }

    // -- images ------------------------------------------------------------

    pub fn upsert_image(&self, img: &ImageInfo) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO images (reference,id,size_bytes,kernel,rootfs,created_at_ms,labels)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(reference) DO UPDATE SET id=?2,size_bytes=?3,kernel=?4,rootfs=?5,
                created_at_ms=?6,labels=?7",
            params![
                img.reference,
                img.id,
                img.size_bytes as i64,
                img.kernel,
                img.rootfs,
                img.created_at_ms,
                serde_json::to_string(&img.labels).unwrap_or_else(|_| "{}".into()),
            ],
        )?;
        Ok(())
    }

    pub fn list_images(&self) -> Result<Vec<ImageInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT * FROM images ORDER BY reference ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok(ImageInfo {
                reference: r.get("reference")?,
                id: r.get("id")?,
                size_bytes: r.get::<_, i64>("size_bytes")?.max(0) as u64,
                kernel: r.get("kernel")?,
                rootfs: r.get("rootfs")?,
                created_at_ms: r.get("created_at_ms")?,
                labels: json_map(r.get::<_, String>("labels")?),
                kind: "oci".into(),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn delete_image(&self, reference: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM images WHERE reference=?1", [reference])?;
        Ok(())
    }
}

fn json_map(s: String) -> std::collections::BTreeMap<String, String> {
    serde_json::from_str(&s).unwrap_or_default()
}

fn flint_net_subnet(octet: u8) -> String {
    format!("10.89.{octet}.0/24")
}

fn map_vm(r: &rusqlite::Row<'_>) -> rusqlite::Result<VmRow> {
    let state: String = r.get("state")?;
    let ports: String = r.get("ports")?;
    let cmd: String = r.get("cmd")?;
    Ok(VmRow {
        info: VmInfo {
            id: r.get("id")?,
            name: r.get("name")?,
            image: r.get("image")?,
            state: state.parse().unwrap_or(VmState::Error),
            cpus: r.get("cpus")?,
            mem_mib: r.get::<_, i64>("mem_mib")?.max(0) as u64,
            created_at_ms: r.get("created_at_ms")?,
            started_at_ms: r.get("started_at_ms")?,
            stopped_at_ms: r.get("stopped_at_ms")?,
            pid: r.get::<_, Option<i64>>("pid")?.map(|p| p as u32),
            exit_code: r.get("exit_code")?,
            boot_ms: r.get::<_, Option<i64>>("boot_ms")?.map(|b| b as u64),
            parent: r.get("parent")?,
            labels: json_map(r.get("labels")?),
            env: json_map(r.get("env")?),
            ports: serde_json::from_str(&ports).unwrap_or_default(),
            cmd: serde_json::from_str(&cmd).unwrap_or_default(),
            exposed_ports: serde_json::from_str(
                &r.get::<_, String>("exposed_ports").unwrap_or_default(),
            )
            .unwrap_or_default(),
            service_spec: r
                .get::<_, Option<String>>("service_spec")
                .unwrap_or(None)
                .and_then(|s| serde_json::from_str(&s).ok()),
            service: r
                .get::<_, Option<String>>("service")
                .unwrap_or(None)
                .and_then(|s| serde_json::from_str(&s).ok()),
            kernel: r.get("kernel")?,
            rootfs: r.get("rootfs")?,
            vm_dir: r.get("vm_dir")?,
            console_log: r.get("console_log")?,
            vmm_log: r.get::<_, Option<String>>("vmm_log")?.unwrap_or_default(),
            workdir: r.get("workdir")?,
            user: r.get("user")?,
            net: r.get("net")?,
            network: r.get("network").unwrap_or(None),
            network_ip: r.get("network_ip").unwrap_or(None),
            aliases: serde_json::from_str(&r.get::<_, String>("aliases").unwrap_or_default())
                .unwrap_or_default(),
            volumes: serde_json::from_str(&r.get::<_, String>("volumes").unwrap_or_default())
                .unwrap_or_default(),
            agent: r.get::<_, i64>("agent")? != 0,
            last_error: r.get("last_error")?,
            idle_secs: r
                .get::<_, Option<i64>>("idle_secs")
                .unwrap_or(None)
                .map(|v| v.max(0) as u64),
            paused_reason: r.get("paused_reason").unwrap_or(None),
            lineage: r.get("lineage").unwrap_or(None),
            rng_reseed: r.get("rng_reseed").unwrap_or(None),
            disk_gib: r
                .get::<_, Option<i64>>("disk_gib")
                .unwrap_or(None)
                .map(|v| v.max(0) as u64),
            timings: None,
        },
        cmdline_extra: r.get("cmdline_extra")?,
        on_fork: r.get("on_fork").unwrap_or(None),
        fork_env: json_map(r.get::<_, String>("fork_env").unwrap_or_default()),
        fork_index: r
            .get::<_, Option<i64>>("fork_index")
            .unwrap_or(None)
            .map(|v| v.max(0) as u32),
    })
}

fn map_snapshot(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotInfo> {
    Ok(SnapshotInfo {
        disk_gib: r
            .get::<_, Option<i64>>("disk_gib")
            .unwrap_or(None)
            .map(|v| v.max(0) as u64),
        id: r.get("id")?,
        name: r.get("name")?,
        vm_id: r.get("vm_id")?,
        vm_name: r.get("vm_name")?,
        created_at_ms: r.get("created_at_ms")?,
        path: r.get("path")?,
        kind: r.get("kind")?,
        parent: r.get("parent")?,
        size_bytes: r.get::<_, i64>("size_bytes")?.max(0) as u64,
        mem_mib: r.get::<_, i64>("mem_mib")?.max(0) as u64,
        cpus: r.get::<_, i64>("cpus")?.max(0) as u32,
        image: r.get("image")?,
        net: r.get("net")?,
        network: r.get("network").unwrap_or(None),
        volumes: serde_json::from_str(&r.get::<_, String>("volumes").unwrap_or_default())
            .unwrap_or_default(),
        env: json_map(r.get::<_, String>("env").unwrap_or_default()),
        workdir: r.get("workdir")?,
        user: r.get("user")?,
        cmd: serde_json::from_str(&r.get::<_, String>("cmd").unwrap_or_default())
            .unwrap_or_default(),
        exposed_ports: serde_json::from_str(
            &r.get::<_, String>("exposed_ports").unwrap_or_default(),
        )
        .unwrap_or_default(),
        service_spec: r
            .get::<_, Option<String>>("service_spec")
            .unwrap_or(None)
            .and_then(|s| serde_json::from_str(&s).ok()),
        service: r
            .get::<_, Option<String>>("service")
            .unwrap_or(None)
            .and_then(|s| serde_json::from_str(&s).ok()),
        labels: json_map(r.get::<_, String>("labels").unwrap_or_default()),
        agent: r.get::<_, i64>("agent").unwrap_or(0) != 0,
        idle_secs: r
            .get::<_, Option<i64>>("idle_secs")
            .unwrap_or(None)
            .map(|v| v.max(0) as u64),
        on_fork: r.get("on_fork").unwrap_or(None),
        fork_env: json_map(r.get::<_, String>("fork_env").unwrap_or_default()),
    })
}

fn insert_vm_on(conn: &Connection, row: &VmRow) -> Result<()> {
    let i = &row.info;
    conn.execute(
        "INSERT INTO vms (id,name,image,state,cpus,mem_mib,created_at_ms,started_at_ms,
                stopped_at_ms,pid,exit_code,boot_ms,parent,labels,env,ports,cmd,exposed_ports,
                service_spec,service,kernel,rootfs,
                vm_dir,console_log,vmm_log,workdir,user,net,agent,last_error,cmdline_extra,volumes,
                idle_secs,paused_reason,lineage,network,network_ip,aliases,on_fork,fork_env,
                fork_index,rng_reseed)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,
                ?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,
                ?41,?42)",
        params![
            i.id,
            i.name,
            i.image,
            i.state.as_str(),
            i.cpus,
            i.mem_mib as i64,
            i.created_at_ms,
            i.started_at_ms,
            i.stopped_at_ms,
            i.pid,
            i.exit_code,
            i.boot_ms.map(|v| v as i64),
            i.parent,
            serde_json::to_string(&i.labels).unwrap_or_else(|_| "{}".into()),
            serde_json::to_string(&i.env).unwrap_or_else(|_| "{}".into()),
            serde_json::to_string(&i.ports).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&i.cmd).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&i.exposed_ports).unwrap_or_else(|_| "[]".into()),
            i.service_spec
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default()),
            i.service
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default()),
            i.kernel,
            i.rootfs,
            i.vm_dir,
            i.console_log,
            i.vmm_log,
            i.workdir,
            i.user,
            i.net,
            i.agent as i64,
            i.last_error,
            row.cmdline_extra,
            serde_json::to_string(&i.volumes).unwrap_or_else(|_| "[]".into()),
            i.idle_secs.map(|v| v as i64),
            i.paused_reason,
            i.lineage,
            i.network,
            i.network_ip,
            serde_json::to_string(&i.aliases).unwrap_or_else(|_| "[]".into()),
            row.on_fork,
            serde_json::to_string(&row.fork_env).unwrap_or_else(|_| "{}".into()),
            row.fork_index.map(|v| v as i64),
            i.rng_reseed,
        ],
    )?;
    conn.execute(
        "UPDATE vms SET disk_gib=?2 WHERE id=?1",
        rusqlite::params![i.id, i.disk_gib.map(|v| v as i64)],
    )?;
    Ok(())
}

fn insert_snapshot_on(conn: &Connection, s: &SnapshotInfo) -> Result<()> {
    conn.execute(
        "INSERT INTO snapshots (id,name,vm_id,vm_name,created_at_ms,path,kind,parent,size_bytes,
                mem_mib,cpus,image,net,env,workdir,user,cmd,exposed_ports,service_spec,service,
                labels,agent,volumes,idle_secs,network,on_fork,fork_env)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,
                ?21,?22,?23,?24,?25,?26,?27)",
        params![
            s.id,
            s.name,
            s.vm_id,
            s.vm_name,
            s.created_at_ms,
            s.path,
            s.kind,
            s.parent,
            s.size_bytes as i64,
            s.mem_mib as i64,
            s.cpus,
            s.image,
            s.net,
            serde_json::to_string(&s.env).unwrap_or_else(|_| "{}".into()),
            s.workdir,
            s.user,
            serde_json::to_string(&s.cmd).unwrap_or_else(|_| "[]".into()),
            serde_json::to_string(&s.exposed_ports).unwrap_or_else(|_| "[]".into()),
            s.service_spec
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default()),
            s.service
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default()),
            serde_json::to_string(&s.labels).unwrap_or_else(|_| "{}".into()),
            s.agent as i64,
            serde_json::to_string(&s.volumes).unwrap_or_else(|_| "[]".into()),
            s.idle_secs.map(|v| v as i64),
            s.network,
            s.on_fork,
            serde_json::to_string(&s.fork_env).unwrap_or_else(|_| "{}".into()),
        ],
    )?;
    conn.execute(
        "UPDATE snapshots SET disk_gib=?2 WHERE id=?1",
        rusqlite::params![s.id, s.disk_gib.map(|v| v as i64)],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, mem: u64, state: VmState) -> VmRow {
        VmRow {
            info: VmInfo {
                disk_gib: None,
                id: name.to_string(),
                name: name.to_string(),
                image: "alpine".into(),
                state,
                cpus: 2,
                mem_mib: mem,
                created_at_ms: 1,
                started_at_ms: None,
                stopped_at_ms: None,
                pid: None,
                exit_code: None,
                boot_ms: None,
                parent: None,
                labels: [("lane".into(), "cli".into())].into(),
                env: [("K".into(), "V".into())].into(),
                ports: vec![PortMapping {
                    host: 8080,
                    guest: 80,
                    protocol: None,
                    bind: None,
                    stride: None,
                }],
                cmd: vec!["echo".into(), "hi".into()],
                exposed_ports: vec![],
                service_spec: None,
                service: None,
                workdir: Some("/".into()),
                user: None,
                net: Some("user".into()),
                network: None,
                network_ip: None,
                aliases: vec![],
                volumes: vec![],
                kernel: "/k".into(),
                rootfs: "/r".into(),
                vm_dir: "/v".into(),
                console_log: "/c".into(),
                vmm_log: "/v.log".into(),
                agent: false,
                last_error: None,
                idle_secs: None,
                paused_reason: None,
                lineage: None,
                rng_reseed: None,
                timings: None,
            },
            cmdline_extra: "init=/sbin/flint-init".into(),
            on_fork: None,
            fork_env: BTreeMap::new(),
            fork_index: None,
        }
    }

    #[test]
    fn round_trip_and_budget_sum() {
        let s = StateStore::open_memory().unwrap();
        s.insert_vm(&row("a", 512, VmState::Running)).unwrap();
        s.insert_vm(&row("b", 256, VmState::Stopped)).unwrap();
        let mut r = s.get_vm("a").unwrap().unwrap();
        assert_eq!(r.info.env["K"], "V");
        assert_eq!(r.info.cmd, vec!["echo", "hi"]);
        assert_eq!(r.cmdline_extra, "init=/sbin/flint-init");
        assert_eq!(s.used_mem_mib().unwrap(), 512);
        r.info.state = VmState::Stopped;
        s.update_vm(&r).unwrap();
        assert_eq!(s.used_mem_mib().unwrap(), 0);
        assert_eq!(s.list_vms().unwrap().len(), 2);
        assert_eq!(s.get_vm_by_name("b").unwrap().unwrap().info.mem_mib, 256);
        s.delete_vm("a").unwrap();
        assert!(s.get_vm("a").unwrap().is_none());
    }

    #[test]
    fn vm_lineage_service_and_pause_fields_round_trip() {
        let s = StateStore::open_memory().unwrap();
        let mut r = row("fields", 512, VmState::Paused);
        r.info.lineage = Some("snap:app-base".into());
        r.info.exposed_ports = vec!["8080/tcp".into(), "9090/tcp".into()];
        r.info.service_spec = Some(ServiceSpec {
            argv: vec!["postgres".into(), "-c".into(), "fsync=off".into()],
            env: [("POSTGRES_PASSWORD".into(), "flint".into())].into(),
            cwd: Some("/tmp".into()),
            user: Some("postgres".into()),
            restart: RestartPolicy::OnFailure,
            stop_signal: Some("SIGTERM".into()),
        });
        r.info.service = Some(ServiceStatus {
            state: ServiceState::Running,
            pid: Some(112),
            exit_code: None,
            signal: None,
            restarts: 3,
            error: None,
        });
        r.info.idle_secs = Some(42);
        r.info.paused_reason = Some("idle".into());
        r.info.network = Some("backend".into());
        r.info.network_ip = Some("10.89.3.7".into());
        r.info.aliases = vec!["db".into(), "postgres".into()];
        r.info.rng_reseed = Some("confirmed".into());
        r.on_fork = Some("echo hook".into());
        r.fork_env = [("DB_HOST".into(), "db-0".into())].into();
        r.fork_index = Some(2);
        s.insert_vm(&r).unwrap();

        let got = s.get_vm("fields").unwrap().unwrap().info;
        assert_eq!(got.lineage.as_deref(), Some("snap:app-base"));
        assert_eq!(got.exposed_ports, vec!["8080/tcp", "9090/tcp"]);
        let spec = got.service_spec.clone().expect("service_spec");
        assert_eq!(spec.argv, vec!["postgres", "-c", "fsync=off"]);
        assert_eq!(spec.restart, RestartPolicy::OnFailure);
        assert_eq!(spec.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(
            spec.env.get("POSTGRES_PASSWORD").map(String::as_str),
            Some("flint")
        );
        let svc = got.service.clone().expect("service");
        assert_eq!(svc.state, ServiceState::Running);
        assert_eq!(svc.pid, Some(112));
        assert_eq!(svc.restarts, 3);
        assert_eq!(got.idle_secs, Some(42));
        assert_eq!(got.paused_reason.as_deref(), Some("idle"));
        assert_eq!(got.network.as_deref(), Some("backend"));
        assert_eq!(got.network_ip.as_deref(), Some("10.89.3.7"));
        assert_eq!(got.aliases, vec!["db", "postgres"]);
        assert_eq!(got.rng_reseed.as_deref(), Some("confirmed"));
        let full = s.get_vm("fields").unwrap().unwrap();
        assert_eq!(full.on_fork.as_deref(), Some("echo hook"));
        assert_eq!(
            full.fork_env.get("DB_HOST").map(String::as_str),
            Some("db-0")
        );
        assert_eq!(full.fork_index, Some(2));
        assert_eq!(full.cmdline_extra, "init=/sbin/flint-init");

        // Exercise the UPDATE path/placeholder numbering too.
        let mut updated = s.get_vm("fields").unwrap().unwrap();
        updated.info.lineage = Some("ws:blog".into());
        updated.info.exposed_ports = vec!["443/tcp".into()];
        updated.info.service_spec.as_mut().unwrap().restart = RestartPolicy::Always;
        updated.info.service = Some(ServiceStatus {
            state: ServiceState::Exited,
            pid: None,
            exit_code: Some(7),
            signal: None,
            restarts: 4,
            error: Some("boom".into()),
        });
        updated.info.idle_secs = Some(0);
        updated.info.paused_reason = None;
        updated.info.network = Some("frontend".into());
        updated.info.network_ip = Some("10.89.4.2".into());
        updated.info.aliases = vec!["web".into()];
        updated.info.rng_reseed = Some("vmgenid-only".into());
        updated.on_fork = None;
        updated.fork_env = [("DB_HOST".into(), "db-9".into())].into();
        updated.fork_index = Some(9);
        s.update_vm(&updated).unwrap();
        let full = s.get_vm("fields").unwrap().unwrap();
        assert_eq!(full.on_fork, None);
        assert_eq!(
            full.fork_env.get("DB_HOST").map(String::as_str),
            Some("db-9")
        );
        assert_eq!(full.fork_index, Some(9));
        assert_eq!(full.cmdline_extra, "init=/sbin/flint-init");
        let got = full.info;
        assert_eq!(got.rng_reseed.as_deref(), Some("vmgenid-only"));
        assert_eq!(got.lineage.as_deref(), Some("ws:blog"));
        assert_eq!(got.exposed_ports, vec!["443/tcp"]);
        assert_eq!(got.service_spec.unwrap().restart, RestartPolicy::Always);
        let svc = got.service.unwrap();
        assert_eq!(svc.state, ServiceState::Exited);
        assert_eq!(svc.exit_code, Some(7));
        assert_eq!(svc.restarts, 4);
        assert_eq!(svc.error.as_deref(), Some("boom"));
        assert_eq!(got.idle_secs, Some(0));
        assert_eq!(got.paused_reason, None);
        assert_eq!(got.network.as_deref(), Some("frontend"));
        assert_eq!(got.network_ip.as_deref(), Some("10.89.4.2"));
        assert_eq!(got.aliases, vec!["web"]);
    }

    #[test]
    fn snapshot_uniqueness_per_vm() {
        let s = StateStore::open_memory().unwrap();
        let snap = SnapshotInfo {
            disk_gib: None,
            id: "s1".into(),
            name: "base".into(),
            vm_id: "vm1".into(),
            vm_name: "one".into(),
            created_at_ms: 5,
            path: "/p".into(),
            kind: "full".into(),
            parent: None,
            size_bytes: 10,
            mem_mib: 512,
            cpus: 2,
            image: "alpine".into(),
            net: Some("user".into()),
            network: None,
            volumes: vec![],
            agent: true,
            env: [("PATH".into(), "/bin".into())].into(),
            workdir: Some("/".into()),
            user: None,
            cmd: vec!["/bin/sh".into()],
            exposed_ports: vec![],
            service_spec: None,
            service: None,
            labels: [("suite".into(), "test".into())].into(),
            idle_secs: None,
            on_fork: None,
            fork_env: BTreeMap::new(),
        };
        s.insert_snapshot(&snap).unwrap();
        assert!(
            s.insert_snapshot(&snap).is_err(),
            "duplicate name must fail"
        );
        assert_eq!(s.list_snapshots(Some("vm1")).unwrap().len(), 1);
        assert_eq!(
            s.get_snapshot_by_name("vm1", "base").unwrap().unwrap().id,
            "s1"
        );
    }

    #[test]
    fn snapshot_network_service_and_fork_defaults_round_trip() {
        let s = StateStore::open_memory().unwrap();
        let snap = SnapshotInfo {
            disk_gib: None,
            id: "s2".into(),
            name: "svc".into(),
            vm_id: "vm2".into(),
            vm_name: "two".into(),
            created_at_ms: 6,
            path: "/p2".into(),
            kind: "full".into(),
            parent: Some("s1".into()),
            size_bytes: 20,
            mem_mib: 1024,
            cpus: 4,
            image: "postgres".into(),
            net: Some("none".into()),
            network: Some("backend".into()),
            volumes: vec![],
            agent: true,
            env: [("PATH".into(), "/bin".into())].into(),
            workdir: Some("/".into()),
            user: Some("postgres".into()),
            cmd: vec!["postgres".into()],
            exposed_ports: vec!["5432/tcp".into()],
            service_spec: Some(ServiceSpec {
                argv: vec!["postgres".into()],
                env: BTreeMap::new(),
                cwd: None,
                user: Some("postgres".into()),
                restart: RestartPolicy::Always,
                stop_signal: None,
            }),
            service: Some(ServiceStatus {
                state: ServiceState::Running,
                pid: Some(7),
                exit_code: None,
                signal: None,
                restarts: 1,
                error: None,
            }),
            labels: [("suite".into(), "test".into())].into(),
            idle_secs: Some(30),
            on_fork: Some("pg_ctl restart".into()),
            fork_env: [("ROLE".into(), "replica".into())].into(),
        };
        s.insert_snapshot(&snap).unwrap();
        let got = s.get_snapshot("s2").unwrap().unwrap();
        assert_eq!(got.network.as_deref(), Some("backend"));
        assert_eq!(got.on_fork.as_deref(), Some("pg_ctl restart"));
        assert_eq!(got, snap);
    }
}
