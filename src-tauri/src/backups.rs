use serde::Serialize;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection, SqlitePool};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tauri_plugin_dialog::DialogExt;
use tempfile::TempDir;
use heyday_core::database::operations::operation;
use heyday_core::database::{operations, MIGRATOR};

// Fingerprint of the alpha initial migration, for a clear fresh-start error.
const ALPHA_INITIAL_CHECKSUM: &[u8] = &[0x70, 0xf9, 0x9b, 0x4a, 0x12, 0x21, 0x10, 0xee, 0xba, 0x4b, 0x47, 0xc9, 0x02, 0xac, 0x9c, 0x06, 0x96, 0x0e, 0xfe, 0x54, 0x38, 0x2e, 0x89, 0xed, 0x31, 0xaa, 0x5d, 0x1b, 0xbe, 0x23, 0x6c, 0x03, 0xe3, 0x15, 0x53, 0x4b, 0x88, 0x96, 0x4d, 0xf0, 0xd0, 0xbc, 0x3a, 0x69, 0x96, 0xb5, 0xca, 0xee];
const CONFIRMATION: &str = "RESTORE BACKUP";

#[derive(Debug, Clone, Serialize)]
pub struct BackupPreview {
    token: String,
    filename: String,
    schema_version: i64,
    accounts: i64,
    transactions: i64,
    currency: Option<String>,
}
#[derive(Debug)]
struct PreparedBackup {
    directory: TempDir,
    preview: BackupPreview,
}
#[derive(Default)]
pub struct BackupState {
    pending: Mutex<Option<PreparedBackup>>,
}
#[derive(Serialize)]
pub struct RestoreResult {
    recovery_path: String,
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
async fn connect(path: &Path, read_only: bool) -> Result<SqliteConnection, String> {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .read_only(read_only)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(10))
            .pragma("trusted_schema", "OFF"),
    )
    .await
    .map_err(|e| format!("Could not open the backup database: {e}"))
}
async fn integrity(conn: &mut SqliteConnection) -> Result<(), String> {
    let result: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| "The selected file is corrupt or is not a SQLite backup.".to_string())?;
    if result != ["ok"] {
        return Err(
            "The backup failed its integrity check. Current data has not been changed.".into(),
        );
    }
    if !sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(conn)
        .await
        .map_err(err)?
        .is_empty()
    {
        return Err("The backup contains broken record references.".into());
    }
    Ok(())
}
async fn schema(conn: &mut SqliteConnection) -> Result<Vec<(String, String, String)>, String> {
    sqlx::query_as("SELECT type,name,sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' AND sql IS NOT NULL ORDER BY type,name").fetch_all(conn).await.map_err(err)
}
// Validate without rewriting bytes: content hashes and IDs are sync identities.
async fn validate_logos(conn: &mut SqliteConnection) -> Result<(), String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};
    use heyday_core::services::logos::{normalize, MAX_BYTES};
    let assets: Vec<(String, String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT id,content_hash,mime_type,width,height,length(data) FROM logo_assets"
    ).fetch_all(&mut *conn).await.map_err(err)?;
    for (id, hash, mime, width, height, size) in assets {
        let invalid = || "The backup contains a corrupt logo image. Current data has not been changed.".to_string();
        if mime != "image/png" || !(1..=128).contains(&width) || !(1..=128).contains(&height)
            || size <= 0 || size > MAX_BYTES as i64 { return Err(invalid()); }
        let bytes: Vec<u8> = sqlx::query_scalar("SELECT data FROM logo_assets WHERE id=?")
            .bind(id).fetch_one(&mut *conn).await.map_err(err)?;
        if format!("{:x}", Sha256::digest(&bytes)) != hash { return Err(invalid()); }
        let (_, w, h) = normalize(&format!("data:image/png;base64,{}", STANDARD.encode(&bytes))).map_err(|_| invalid())?;
        if (width, height) != (i64::from(w), i64::from(h)) { return Err(invalid()); }
    }
    Ok(())
}
async fn validate(conn: &mut SqliteConnection) -> Result<i64, String> {
    integrity(conn).await?;
    let history: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version,checksum,success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *conn)
            .await
            .map_err(|_| {
                "This is not a supported Heyday Money backup (migration history is missing)."
                    .to_string()
            })?;
    if history.is_empty() {
        return Err("This backup has no Heyday Money migration history.".into());
    }
    if history[0].0 == 1 && history[0].1.as_slice() == ALPHA_INITIAL_CHECKSUM {
        return Err("Alpha backups cannot be restored into this fresh beta database. Your original alpha database and backup files remain unchanged.".into());
    }
    let known: Vec<_> = MIGRATOR.iter().collect();
    if history.len() > known.len() || history.last().unwrap().0 > known.last().unwrap().version {
        return Err(
            "This backup was created by a newer app. Update Heyday Money before restoring it."
                .into(),
        );
    }
    for (index, (version, checksum, success)) in history.iter().enumerate() {
        if !success
            || *version != known[index].version
            || checksum.as_slice() != known[index].checksum.as_ref()
        {
            return Err(
                "The backup's migration history is incomplete or incompatible with this app."
                    .into(),
            );
        }
    }
    // Compare the actual schema, not just user-editable migration metadata. This
    // also rejects extra triggers, views and tables before trusting file contents.
    let mut reference = SqliteConnection::connect("sqlite::memory:")
        .await
        .map_err(err)?;
    let prefix = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            known[..history.len()]
                .iter()
                .map(|m| (*m).clone())
                .collect(),
        ),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    };
    prefix.run_direct(&mut reference).await.map_err(err)?;
    if schema(conn).await? != schema(&mut reference).await? {
        return Err("The backup schema does not match a supported Heyday Money database.".into());
    }
    let settings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM settings WHERE id=1")
        .fetch_one(&mut *conn)
        .await
        .map_err(err)?;
    if settings != 1 {
        return Err("The backup is missing its application settings.".into());
    }
    if history.last().unwrap().0 >= 14 { heyday_core::services::insurance::validate_database(conn).await?; }
    if history.last().unwrap().0 >= 12 {
        heyday_core::services::tracking::validate_database(conn).await?;
    }
    validate_logos(conn).await?;
    Ok(history.last().unwrap().0)
}
async fn vacuum(conn: &mut SqliteConnection, path: &Path) -> Result<(), String> {
    sqlx::query("VACUUM INTO ?")
        .bind(
            path.to_str()
                .ok_or("Choose a file with a supported path.")?,
        )
        .execute(conn)
        .await
        .map_err(|e| format!("Could not create the database snapshot: {e}"))?;
    // Windows FlushFileBuffers (used by sync_all) requires a writable handle.
    // Open only the newly created snapshot, without creating or truncating it.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.sync_all())
        .map_err(err)
}
async fn clear_sync_metadata(conn: &mut SqliteConnection) -> Result<(), String> {
    // Older beta snapshots predate sync. Preserve their schema so the normal
    // staged migration path can validate and upgrade them on restore.
    let has_sync: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='cloud_sync_binding')")
        .fetch_one(&mut *conn).await.map_err(err)?;
    if !has_sync { return Ok(()); }
    sqlx::query("PRAGMA secure_delete=ON").execute(&mut *conn).await.map_err(err)?;
    let mut tx=conn.begin().await.map_err(err)?;
    for table in ["cloud_sync_binding", "cloud_sync_pending", "cloud_sync_dirty", "cloud_sync_shadow"] {
        sqlx::query(&format!("DELETE FROM {table}")).execute(&mut *tx).await.map_err(err)?;
    }
    tx.commit().await.map_err(err)?;
    sqlx::query("VACUUM").execute(conn).await.map_err(err)?;
    Ok(())
}
async fn sanitize_sync_snapshot(path: &Path) -> Result<(), String> {
    let mut conn=connect(path,false).await?;
    clear_sync_metadata(&mut conn).await?;
    conn.close().await.map_err(err)?;
    std::fs::OpenOptions::new().write(true).open(path).and_then(|f|f.sync_all()).map_err(err)
}
async fn prepare(source: &Path) -> Result<PreparedBackup, String> {
    if !source.is_file() {
        return Err("Choose an existing Heyday Money backup file.".into());
    }
    let mut original = connect(source, true).await?;
    validate(&mut original).await?;
    let directory = tempfile::tempdir().map_err(err)?;
    let path = directory.path().join("restore.db");
    vacuum(&mut original, &path).await?;
    original.close().await.map_err(err)?;
    let mut staged = connect(&path, false).await?;
    let schema_version = validate(&mut staged).await?;
    MIGRATOR
        .run_direct(&mut staged)
        .await
        .map_err(|e| format!("Could not upgrade this backup: {e}"))?;
    clear_sync_metadata(&mut staged).await?;
    validate(&mut staged).await?;
    let preview = BackupPreview {
        token: sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
            .fetch_one(&mut staged)
            .await
            .map_err(err)?,
        filename: source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        schema_version,
        accounts: sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&mut staged)
            .await
            .map_err(err)?,
        transactions: sqlx::query_scalar("SELECT COUNT(*) FROM transactions")
            .fetch_one(&mut staged)
            .await
            .map_err(err)?,
        currency: sqlx::query_scalar("SELECT currency FROM settings WHERE id=1")
            .fetch_one(&mut staged)
            .await
            .map_err(err)?,
    };
    staged.close().await.map_err(err)?;
    Ok(PreparedBackup { directory, preview })
}
pub(crate) fn protect_live_path(pool: &SqlitePool, target: &Path) -> Result<(), String> {
    let options = pool.connect_options();
    let live = options.get_filename();
    let parent = target
        .parent()
        .ok_or("Choose a backup destination folder.")?
        .canonicalize()
        .map_err(err)?;
    let normalized = parent.join(target.file_name().ok_or("Choose a backup filename.")?);
    let live = live.canonicalize().map_err(err)?;
    let resolved = if target.exists() {
        target.canonicalize().map_err(err)?
    } else {
        normalized
    };
    if resolved == live
        || resolved == PathBuf::from(format!("{}-wal", live.display()))
        || resolved == PathBuf::from(format!("{}-shm", live.display()))
        || resolved == PathBuf::from(format!("{}-journal", live.display()))
    {
        return Err(
            "Choose a backup file outside the active database and its journal files.".into(),
        );
    }
    Ok(())
}
async fn export(pool: &SqlitePool, target: &Path) -> Result<(), String> {
    protect_live_path(pool, target)?;
    // Snapshot next to the destination; rename publishes it atomically only after
    // completion. An export failure never truncates an existing backup.
    let stage = tempfile::tempdir_in(target.parent().ok_or("Choose a destination folder.")?)
        .map_err(err)?;
    let snapshot = stage.path().join("export.db");
    let mut conn = pool.acquire().await.map_err(err)?;
    vacuum(&mut conn, &snapshot).await?;
    sanitize_sync_snapshot(&snapshot).await?;
    std::fs::rename(snapshot, target).map_err(|e| format!("Could not save the backup: {e}"))
}
async fn replace(
    pool: &SqlitePool,
    backup: &PreparedBackup,
    recovery_dir: &Path,
) -> Result<PathBuf, String> {
    // Caller holds the exclusive database-operation guard. No app command can
    // write between the recovery snapshot and the atomic replacement.
    std::fs::create_dir_all(recovery_dir)
        .map_err(|e| format!("Could not create the recovery folder. Restore stopped: {e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(err)?
        .as_nanos();
    let recovery = recovery_dir.join(format!("before-restore-{stamp}.db"));
    let mut live = pool.acquire().await.map_err(err)?;
    vacuum(&mut live, &recovery).await?;
    drop(live);
    sanitize_sync_snapshot(&recovery).await?;
    // Use a dedicated connection: pooled connections keep foreign keys enabled.
    // Disable triggers only transactionally while copying exact validated data;
    // restoring history must not replay ledger or statement-review side effects.
    let mut conn = SqliteConnection::connect_with(
        &pool.connect_options().as_ref().clone().foreign_keys(false),
    )
    .await
    .map_err(err)?;
    sqlx::query("ATTACH DATABASE ? AS backup")
        .bind(
            backup
                .directory
                .path()
                .join("restore.db")
                .to_str()
                .ok_or("Invalid backup path.")?,
        )
        .execute(&mut conn)
        .await
        .map_err(err)?;
    let result: Result<(), String> = async {
        let mut tx = conn.begin().await.map_err(err)?;
        let triggers: Vec<(String,String)> = sqlx::query_as("SELECT name,sql FROM main.sqlite_schema WHERE type='trigger' ORDER BY name").fetch_all(&mut *tx).await.map_err(err)?;
        let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM main.sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' AND name<>'_sqlx_migrations' ORDER BY name").fetch_all(&mut *tx).await.map_err(err)?;
        for (name,_) in &triggers { sqlx::query(&format!("DROP TRIGGER {}",quote(name))).execute(&mut *tx).await.map_err(err)?; }
        for name in &tables { sqlx::query(&format!("DELETE FROM main.{}",quote(name))).execute(&mut *tx).await.map_err(err)?; }
        for name in &tables { sqlx::query(&format!("INSERT INTO main.{0} SELECT * FROM backup.{0}",quote(name))).execute(&mut *tx).await.map_err(err)?; }
        sqlx::query("DELETE FROM main.sqlite_sequence").execute(&mut *tx).await.map_err(err)?;
        sqlx::query("INSERT INTO main.sqlite_sequence SELECT * FROM backup.sqlite_sequence").execute(&mut *tx).await.map_err(err)?;
        for (_,sql) in &triggers { sqlx::query(sql).execute(&mut *tx).await.map_err(err)?; }
        if !sqlx::query("PRAGMA main.foreign_key_check").fetch_all(&mut *tx).await.map_err(err)?.is_empty() { return Err("Restored records have invalid references. Restore rolled back.".into()); }
        tx.commit().await.map_err(err)
    }.await;
    // Explicit close also completes any queued transaction rollback before the
    // maintenance guard is released, including error/cancellation paths.
    let _ = conn.close().await;
    result.map_err(|e| format!("Could not restore the backup. Original data remains available; recovery snapshot: {}. {e}",recovery.display()))?;
    Ok(recovery)
}
#[tauri::command]
pub async fn export_backup(
    app: tauri::AppHandle,
    pool: tauri::State<'_, SqlitePool>,
) -> Result<Option<String>, String> {
    let picker = app.clone();
    let selected = tauri::async_runtime::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_title("Export Heyday Money backup")
            .add_filter("Heyday Money backup", &["db"])
            .set_file_name("heyday-money-backup.db")
            .blocking_save_file()
    })
    .await
    .map_err(err)?;
    let Some(path) = selected else {
        return Ok(None);
    };
    let path = path.into_path().map_err(err)?;
    let _guard = operation()?;
    export(pool.inner(), &path).await?;
    Ok(Some(path.to_string_lossy().into_owned()))
}
#[tauri::command]
pub async fn preview_backup(
    app: tauri::AppHandle,
    state: tauri::State<'_, BackupState>,
) -> Result<Option<BackupPreview>, String> {
    state.pending.lock().map_err(err)?.take();
    let picker = app.clone();
    let selected = tauri::async_runtime::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_title("Choose Heyday Money backup")
            .add_filter("SQLite backup", &["db", "sqlite", "sqlite3"])
            .blocking_pick_file()
    })
    .await
    .map_err(err)?;
    let Some(path) = selected else {
        return Ok(None);
    };
    let prepared = prepare(&path.into_path().map_err(err)?).await?;
    let preview = prepared.preview.clone();
    *state.pending.lock().map_err(err)? = Some(prepared);
    Ok(Some(preview))
}
#[tauri::command]
pub fn cancel_backup_restore(state: tauri::State<'_, BackupState>) -> Result<(), String> {
    state.pending.lock().map_err(err)?.take();
    Ok(())
}
#[tauri::command]
pub async fn restore_backup(
    pool: tauri::State<'_, SqlitePool>,
    state: tauri::State<'_, BackupState>,
    token: String,
    confirmation: String,
) -> Result<RestoreResult, String> {
    if confirmation != CONFIRMATION {
        return Err("Type RESTORE BACKUP to confirm replacement of your current data.".into());
    }
    let prepared = {
        let mut pending = state.pending.lock().map_err(err)?;
        if pending.as_ref().is_none_or(|p| p.preview.token != token) {
            return Err("The backup selection expired. Choose the file again.".into());
        }
        pending.take().unwrap()
    };
    let _guard = operations::exclusive().await;
    // Never trust a path supplied by the webview: restore only our staged file.
    let mut checked = connect(&prepared.directory.path().join("restore.db"), true).await?;
    validate(&mut checked).await?;
    checked.close().await.map_err(err)?;
    let directory = pool
        .connect_options()
        .get_filename()
        .parent()
        .ok_or("Database folder unavailable.")?
        .join("backups");
    let recovery = match replace(pool.inner(), &prepared, &directory).await {
        Ok(path) => path,
        Err(error) => {
            *state.pending.lock().map_err(err)? = Some(prepared);
            return Err(error);
        }
    };
    Ok(RestoreResult {
        recovery_path: recovery.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{sqlite::SqlitePoolOptions, Row};
    async fn database(path: &Path) -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .foreign_keys(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        pool
    }
    async fn populate(pool: &SqlitePool) {
        sqlx::raw_sql("UPDATE settings SET currency='THB',period_start_day=28;
        INSERT INTO logo_assets VALUES('logo','hash','image/png',1,1,X'89504E47','2026-01-01');
        INSERT INTO institutions(id,name,name_key,logo_mode,logo_asset_id) VALUES('custom','Custom Bank','custom bank','custom','logo');
        INSERT INTO accounts(id,name,type,opening_balance,current_balance,institution_id,is_archived,loan_type) VALUES('bank','Bank','bank',9007199254740993,9007199254740993,'custom',0,NULL),('card','Card','credit_card',100000,70000,NULL,0,NULL),('loan','Paid loan','loan',0,0,NULL,1,'personal_loan');
        INSERT INTO loan_payoffs VALUES('loan','2026-01-01');
        INSERT INTO payees(id,name,name_key,logo_asset_id) VALUES('payee','Shop','shop','logo');
        INSERT INTO incomes(id,name,destination_account_id,type,estimated_amount,recurrence_day_of_month) VALUES('income','Salary','bank','salary',500000,28);
        INSERT INTO income_deductions(id,income_id,name,amount) VALUES('deduction','income','Tax',10000);
        INSERT INTO transactions(id,type,account_id,destination_account_id,amount,date,description,income_source_id) VALUES('receipt','income','bank',NULL,490000,'2026-01-28','Salary','income'),('payment','repayment','bank','card',30000,'2026-02-13','Card payment',NULL);
        INSERT INTO transactions(id,type,account_id,amount,date,description,payee_id,category_id) VALUES('expense','expense','card',10000,'2026-01-10','Purchase','payee','planner-expense-0');
        INSERT INTO installments(id,name,account_id,debt_account_id,monthly_amount,installment_count,first_due_date,purchase_transaction_id) VALUES('installment','Phone','bank','card',1000,6,'2026-01-28','expense');
        INSERT INTO subscription_providers(id,name,name_key,logo_mode,logo_asset_id,is_archived) VALUES('music-provider','Music provider','music provider','custom','logo',1);
        INSERT INTO subscriptions(id,name,account_id,amount,frequency,first_billing_date,logo_asset_id,managed_via,management_url,provider_id) VALUES('subscription','Music','bank',1000,'monthly','2026-01-01','logo','apple_app_store','https://example.com/subscriptions','music-provider');
        INSERT INTO payment_plans(id,name,type,account_id,amount,date) VALUES('plan','Rent','expense','bank',100000,'2099-01-01');
        INSERT INTO planner_items(id,category_id,name,schedule_amount,schedule_start,schedule_end) VALUES('manual','expenses','Cash expense',100,'2026-01','2026-12');
        INSERT INTO planner_amounts VALUES('manual','2026-02',0);
        INSERT INTO planner_income_amounts VALUES('income','2026-02',0);
        INSERT INTO planner_deduction_amounts VALUES('deduction','2026-02',20000);
        INSERT INTO planner_installment_amounts VALUES('installment','2026-02',0);
        INSERT INTO planner_debt_amounts VALUES('loan','2026-01',100);
        INSERT INTO planner_months VALUES('2026-01','complete');
        INSERT INTO planner_opening VALUES(1,'2026-01',-100);
        INSERT INTO card_statements VALUES('statement','card','2026-01-01','2026-01-23','2026-02-13',100000,10000,0);
        INSERT INTO card_statement_entries VALUES('statement','expense');
        INSERT INTO card_statement_installments VALUES('statement','installment','2026-01-28');
        INSERT INTO card_payment_plans VALUES('statement','bank','2026-02-13','full',100000);
        INSERT INTO card_payment_allocations VALUES('payment','statement');
        INSERT INTO salary_payments VALUES('payroll','income','2026-01','2026-01-28',500000,490000,'[]');
        INSERT INTO salary_payment_transactions VALUES('receipt','payroll','net');
        INSERT INTO card_limit_groups VALUES('group','Shared','shared',500000);
        INSERT INTO card_limit_members VALUES('card','group');
        INSERT INTO reconciliations(id,account_id,confirmed_balance,opening_balance) VALUES(30,'bank',9007199254740993,9007199254740993);
        UPDATE transaction_verifications SET status='reconciled',reconciliation_id=30 WHERE transaction_id='receipt' AND account_id='bank';
        INSERT INTO reconciliation_entries VALUES(30,'receipt','2026-01-28','Salary','income',490000);
        INSERT INTO loan_facilities VALUES('loan',1000000);
        INSERT INTO loan_contracts(id,account_id,name,principal,remaining_principal,borrowing_date,receiving_account_id,payment_account_id,interest_rate,monthly_amount,installment_count,first_due_date,borrowing_kind) VALUES('contract','loan','Historic contract',10000,0,'2025-01-01','bank','bank',7500,1000,10,'2025-02-01','existing');").execute(pool).await.unwrap();
        use sha2::{Digest, Sha256};
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[0, 0, 0, 255]).unwrap();
        }
        sqlx::query("UPDATE logo_assets SET data=?,content_hash=? WHERE id='logo'")
            .bind(&bytes).bind(format!("{:x}", Sha256::digest(&bytes))).execute(pool).await.unwrap();
    }
    // Compare every data table, including exact integers, blob bytes, timestamps,
    // explicit zeros, archived accounts and foreign-key identities.
    async fn contents(pool: &SqlitePool) -> Vec<(String, Vec<String>)> {
        let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type='table' AND (name NOT GLOB 'sqlite_*' OR name='sqlite_sequence') AND name<>'_sqlx_migrations' ORDER BY name").fetch_all(pool).await.unwrap();
        let mut result = Vec::new();
        for table in tables {
            let columns = sqlx::query(&format!("PRAGMA table_info({})", quote(&table)))
                .fetch_all(pool)
                .await
                .unwrap();
            let values = columns
                .iter()
                .map(|c| format!("quote({})", quote(c.get::<String, _>("name").as_str())))
                .collect::<Vec<_>>()
                .join(" || ',' || ");
            let mut rows: Vec<String> =
                sqlx::query_scalar(&format!("SELECT {values} FROM {}", quote(&table)))
                    .fetch_all(pool)
                    .await
                    .unwrap();
            rows.sort();
            result.push((table, rows));
        }
        result
    }
    #[tokio::test]
    async fn round_trip_preserves_all_tables_and_recovery_restores_previous_data() {
        let directory = tempfile::tempdir().unwrap();
        let source = database(&directory.path().join("source.db")).await;
        populate(&source).await;
        sqlx::query("INSERT INTO balance_adjustments(id,account_id,date,reason,amount) VALUES('correction','card','2026-02-14','Missing starting balance',533508)").execute(&source).await.unwrap();

        sqlx::raw_sql("INSERT INTO accounts(id,name,type) VALUES('cash','Cash','cash'); INSERT INTO account_logos VALUES('cash','logo')").execute(&source).await.unwrap();
        let expected = contents(&source).await;
        let file = directory.path().join("export.db");
        export(&source, &file).await.unwrap();
        let prepared = prepare(&file).await.unwrap();
        assert_eq!(prepared.preview.accounts, 4);
        assert_eq!(prepared.preview.transactions, 3);
        assert_eq!(prepared.preview.currency.as_deref(), Some("THB"));
        let target = database(&directory.path().join("target.db")).await;
        sqlx::query("UPDATE settings SET currency='USD',period_start_day=1")
            .execute(&target)
            .await
            .unwrap();
        let previous = contents(&target).await;
        let recovery = replace(&target, &prepared, &directory.path().join("backups"))
            .await
            .unwrap();
        assert_eq!(contents(&target).await, expected);
        let mut connection = target.acquire().await.unwrap();
        validate(&mut connection).await.unwrap();
        drop(connection);
        let recovered = prepare(&recovery).await.unwrap();
        replace(&target, &recovered, &directory.path().join("backups"))
            .await
            .unwrap();
        assert_eq!(contents(&target).await, previous);
        // Cached pooled connections continue to work after restore.
        sqlx::query("UPDATE settings SET period_start_day=25")
            .execute(&target)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT period_start_day FROM settings")
                .fetch_one(&target)
                .await
                .unwrap(),
            25
        );
    }
    #[tokio::test]
    async fn corrupt_and_missing_logos_reject_restore_without_changing_files() {
        use sha2::{Digest, Sha256};
        let directory = tempfile::tempdir().unwrap();
        let source = database(&directory.path().join("source.db")).await;
        populate(&source).await;
        let target = database(&directory.path().join("target.db")).await;
        let previous = contents(&target).await;
        for (index, mutation) in [
            "UPDATE logo_assets SET data=X'89504E47'",
            "UPDATE logo_assets SET content_hash='wrong'",
            "UPDATE logo_assets SET width=2",
            "DELETE FROM logo_assets WHERE id='logo'",
        ].iter().enumerate() {
            let file = directory.path().join(format!("bad-{index}.db"));
            export(&source, &file).await.unwrap();
            let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&file).foreign_keys(false)).await.unwrap();
            sqlx::query(mutation).execute(&mut conn).await.unwrap();
            if index == 0 {
                sqlx::query("UPDATE logo_assets SET content_hash=?")
                    .bind(format!("{:x}", Sha256::digest([0x89, 0x50, 0x4e, 0x47])))
                    .execute(&mut conn).await.unwrap();
            }
            conn.close().await.unwrap();
            let original = std::fs::read(&file).unwrap();
            let error = prepare(&file).await.unwrap_err();
            assert!(error.contains(if index == 3 { "broken record references" } else { "corrupt logo" }), "{error}");
            assert_eq!(std::fs::read(&file).unwrap(), original);
            assert_eq!(contents(&target).await, previous);
        }
    }

    #[tokio::test]
    async fn tracking_backup_round_trip_preserves_metadata_events_and_balances() {
        use heyday_core::services::tracking;
        let directory = tempfile::tempdir().unwrap();
        let source = database(&directory.path().join("tracking-source.db")).await;
        heyday_core::database::settings::save_currency(&source, "THB").await.unwrap();
        let draft = serde_json::from_value(serde_json::json!({"name":"Car","subtype":"vehicle","currency":"THB","opening_value":"60000000","opening_date":"2024-01-01"})).unwrap();
        let asset = tracking::create(&source, draft).await.unwrap();
        tracking::record(&source, tracking::EventInput {
            cash_account_id: None,
            id: "valuation".into(), account_id: asset.id.clone(), expected_revision: "0".into(), currency: "THB".into(), date: "2024-02-01".into(), notes: "Appraisal".into(),
            action: tracking::EventAction::Value { value: "55000000".into() },
        }).await.unwrap();
        sqlx::query("INSERT INTO accounts(id,name,type,opening_balance,current_balance) VALUES('tracking-bank','Bank','bank',2000000,2000000)").execute(&source).await.unwrap();
        let receivable = tracking::create(&source,serde_json::from_value(serde_json::json!({"name":"Receivable","subtype":"receivable","currency":"THB","opening_value":"0","opening_date":"2024-01-01"})).unwrap()).await.unwrap();
        for (id,revision,action,cash) in [
            ("lend","0",tracking::EventAction::Lend{principal:"1000000".into()},Some("tracking-bank".into())),
            ("receive","1",tracking::EventAction::Receive{principal:"200000".into(),interest:"5000".into()},Some("tracking-bank".into())),
            ("undo","2",tracking::EventAction::Reverse{event_id:"receive".into()},None),
        ] {
            tracking::record(&source,tracking::EventInput { id:id.into(),account_id:receivable.id.clone(),expected_revision:revision.into(),currency:"THB".into(),date:"2024-02-01".into(),notes:String::new(),action,cash_account_id:cash }).await.unwrap();
        }
        let expected = contents(&source).await;
        let file = directory.path().join("tracking.db");
        export(&source, &file).await.unwrap();
        let original = std::fs::read(&file).unwrap();
        let prepared = prepare(&file).await.unwrap();
        let target = database(&directory.path().join("tracking-target.db")).await;
        replace(&target, &prepared, &directory.path().join("recovery")).await.unwrap();
        assert_eq!(contents(&target).await, expected);
        assert_eq!(std::fs::read(file).unwrap(), original);
        let restored = tracking::get(&target, &asset.id).await.unwrap();
        assert_eq!(restored.current_value, "55000000");
        assert_eq!(restored.revision, "1");
        assert_eq!(restored.latest_valuation_date, "2024-02-01");
    }

    #[tokio::test]
    async fn beta_one_backup_upgrades_staged_copy_and_preserves_original() {
        let directory=tempfile::tempdir().unwrap();
        let source=SqlitePoolOptions::new().max_connections(1).connect_with(SqliteConnectOptions::new().filename(directory.path().join("source.db")).create_if_missing(true)).await.unwrap();
        let baseline=sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(MIGRATOR.iter().filter(|m|m.version==1).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        baseline.run(&source).await.unwrap();
        sqlx::raw_sql("UPDATE settings SET currency='THB'; INSERT INTO accounts(id,name,type,opening_balance,current_balance) VALUES('bank','Bank','bank',9007199254740993,9007199254740993);").execute(&source).await.unwrap();
        let file=directory.path().join("beta-one.db"); export(&source,&file).await.unwrap();
        let original=std::fs::read(&file).unwrap();
        let prepared=prepare(&file).await.unwrap();
        let target=database(&directory.path().join("target.db")).await;
        replace(&target,&prepared,&directory.path().join("recovery")).await.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(),original);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT current_balance FROM accounts WHERE id='bank'").fetch_one(&target).await.unwrap(),9007199254740993);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM salary_payments").fetch_one(&target).await.unwrap(),0);
        let history:Vec<i64>=sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version").fetch_all(&target).await.unwrap();
        assert_eq!(history,vec![1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]);
    }

    #[tokio::test]
    async fn backups_and_restore_never_copy_sync_ownership_or_pending_uploads() {
        let dir=tempfile::tempdir().unwrap();let source=dir.path().join("live.db");let pool=database(&source).await;
        crate::cloud_sync_store::enable(&pool,"https://api.example.test/","private-account","dataset","key").await.unwrap();
        assert!(crate::cloud_sync_store::binding(&pool).await.unwrap().is_some());
        sqlx::query("INSERT INTO ledger_sync_imports(group_id,payload) VALUES('history','{\"currency\":\"THB\",\"protected\":true,\"entries\":[]}')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO ledger_sync_members(transaction_id,group_id) VALUES('deleted-entry','history')").execute(&pool).await.unwrap();
        let backup=dir.path().join("export.db");export(&pool,&backup).await.unwrap();
        let mut exported=connect(&backup,false).await.unwrap();
        for table in ["cloud_sync_binding","cloud_sync_dirty","cloud_sync_pending","cloud_sync_shadow"] {
            let count:i64=sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}")).fetch_one(&mut exported).await.unwrap();assert_eq!(count,0);
        }
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM ledger_sync_imports").fetch_one(&mut exported).await.unwrap(),1);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM ledger_sync_members").fetch_one(&mut exported).await.unwrap(),1);
        exported.close().await.unwrap();
        assert!(crate::cloud_sync_store::binding(&pool).await.unwrap().is_some());
        // Even a raw copy containing device state is sanitized during preparation.
        let raw=dir.path().join("raw.db");vacuum(&mut pool.acquire().await.unwrap(),&raw).await.unwrap();
        let prepared=prepare(&raw).await.unwrap();
        replace(&pool,&prepared,&dir.path().join("recovery")).await.unwrap();
        assert!(crate::cloud_sync_store::binding(&pool).await.unwrap().is_none());
        let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM cloud_sync_dirty").fetch_one(&pool).await.unwrap();assert_eq!(count,0);
    }

    #[tokio::test]
    async fn applied_complete_sync_migration_upgrades_without_changing_data_or_history() {
        // This is the checksum already installed by the original beta.5 build.
        // Even whitespace changes to migration 8 must fail this regression test.
        let original = MIGRATOR.iter().find(|m| m.version == 8).unwrap();
        let checksum: String = original.checksum.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(checksum, "735bacdce83d50164ad239aeecc79d7f8aa1dd5ba7c1b96daaed108284f0e9004b0aa0fd0d5c830f98876a3991775010");

        let directory = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(
            SqliteConnectOptions::new().filename(directory.path().join("old.db"))
                .create_if_missing(true).foreign_keys(true),
        ).await.unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: Cow::Owned(MIGRATOR.iter().filter(|m| m.version <= 8).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        populate(&pool).await;
        crate::cloud_sync_store::enable(&pool,"https://example.test","account","dataset","key").await.unwrap();
        sqlx::raw_sql("UPDATE cloud_sync_binding SET financial_enabled=1,income_enabled=1,planner_enabled=1,full_enabled=1; INSERT INTO cloud_sync_pending(id,record_id,revision,request) VALUES(1,'planner-expense-0',1,'{\"savedCiphertext\":\"unchanged\"}');").execute(&pool).await.unwrap();
        let mut before = contents(&pool).await;
        before.push(("account_logos".into(), Vec::new()));
        before.push(("balance_adjustments".into(), Vec::new()));
        before.push(("tracking_accounts".into(), Vec::new()));
        before.push(("tracking_events".into(), Vec::new()));
        before.push(("tracking_entries".into(), Vec::new()));
        for table in ["insurance_policies","insurance_sources","insurance_links","insurance_entries","insurance_categories"] { before.push((table.into(),Vec::new())); }
        before.sort_by(|a, b| a.0.cmp(&b.0));
        // Migration 10 appends the default monthly planning flag to existing sources.
        for (table, rows) in &mut before {
            if table == "incomes" { for row in rows { row.push_str(",0"); } }
        }
        let history: Vec<(i64,Vec<u8>,bool)> = sqlx::query_as("SELECT version,checksum,success FROM _sqlx_migrations ORDER BY version").fetch_all(&pool).await.unwrap();
        let backup = directory.path().join("migration-eight.db");
        export(&pool,&backup).await.unwrap();
        let backup_bytes = std::fs::read(&backup).unwrap();

        MIGRATOR.run(&pool).await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        assert_eq!(contents(&pool).await,before);
        let after: Vec<(i64,Vec<u8>,bool)> = sqlx::query_as("SELECT version,checksum,success FROM _sqlx_migrations WHERE version<=8 ORDER BY version").fetch_all(&pool).await.unwrap();
        assert_eq!(after,history);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name LIKE 'full_sync_remote_%'").fetch_one(&pool).await.unwrap(),6);
        // The additive migration installs the remote safety behavior too.
        sqlx::raw_sql("UPDATE cloud_sync_binding SET applying=1; UPDATE card_statements SET needs_review=1 WHERE id='statement';").execute(&pool).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM cloud_sync_dirty WHERE record_id='metadata:statement:statement'").fetch_one(&pool).await.unwrap(),1);

        // Existing migration-8 backups still validate and upgrade in a staged copy.
        let prepared = prepare(&backup).await.unwrap();
        let mut staged = connect(&prepared.directory.path().join("restore.db"),true).await.unwrap();
        assert_eq!(validate(&mut staged).await.unwrap(),15);
        assert_eq!(std::fs::read(&backup).unwrap(),backup_bytes);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM cloud_sync_pending").fetch_one(&mut staged).await.unwrap(),0);
    }
    #[tokio::test]
    async fn corrupt_foreign_newer_and_tampered_backups_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.db");
        std::fs::write(&file, b"not sqlite").unwrap();
        assert!(prepare(&file).await.is_err());
        let foreign = dir.path().join("foreign.db");
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&foreign)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query("CREATE TABLE something(id INTEGER)")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        assert!(prepare(&foreign)
            .await
            .unwrap_err()
            .contains("not a supported"));
        let path = dir.path().join("valid.db");
        let pool = database(&path).await;
        sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(999,'new',1,X'00',0)").execute(&pool).await.unwrap();
        assert!(prepare(&path).await.unwrap_err().contains("newer app"));
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=999")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum=X'00' WHERE version=1")
            .execute(&pool)
            .await
            .unwrap();
        assert!(prepare(&path).await.unwrap_err().contains("incompatible"));
        sqlx::query("UPDATE _sqlx_migrations SET checksum=? WHERE version=1")
            .bind(MIGRATOR.iter().next().unwrap().checksum.as_ref())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER unexpected AFTER UPDATE ON settings BEGIN SELECT 1; END")
            .execute(&pool)
            .await
            .unwrap();
        assert!(prepare(&path).await.unwrap_err().contains("schema"));
        sqlx::query("DROP TRIGGER unexpected")
            .execute(&pool)
            .await
            .unwrap();
        let mut invalid = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(false),
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO incomes(id,name,destination_account_id,type,estimated_amount,recurrence_day_of_month) VALUES('bad','Broken','missing','salary',100,1)").execute(&mut invalid).await.unwrap();
        invalid.close().await.unwrap();
        assert!(prepare(&path)
            .await
            .unwrap_err()
            .contains("broken record references"));
    }
    #[tokio::test]
    async fn alpha_backup_is_rejected_without_changing_source_or_beta_data() {
        let alpha = sqlx::migrate!("./tests/fixtures/alpha-migrations");
        assert_eq!(alpha.iter().next().unwrap().checksum.as_ref(), ALPHA_INITIAL_CHECKSUM);
        for count in [1, 6, 40] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("alpha.db");
            let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).create_if_missing(true)).await.unwrap();
            let prefix = sqlx::migrate::Migrator {
                migrations: Cow::Owned(alpha.iter().take(count).cloned().collect()),
                ..sqlx::migrate::Migrator::DEFAULT
            };
            prefix.run_direct(&mut conn).await.unwrap();
            sqlx::query("INSERT INTO accounts(id,name,type,opening_balance) VALUES('old','Old bank','bank',9007199254740993)").execute(&mut conn).await.unwrap();
            conn.close().await.unwrap();
            let before = std::fs::read(&path).unwrap();
            let target = database(&dir.path().join("beta.db")).await;
            populate(&target).await;
            let target_before = contents(&target).await;
            assert!(prepare(&path).await.unwrap_err().contains("Alpha backups cannot be restored"));
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(contents(&target).await, target_before);
        }
    }
    #[tokio::test]
    async fn failed_export_and_restore_keep_existing_files_and_live_data_usable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let pool = database(&path).await;
        populate(&pool).await;
        let expected = contents(&pool).await;
        assert!(export(&pool, &path).await.is_err());
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(export(&pool, &PathBuf::from(format!("{}{suffix}", path.display()))).await.is_err());
        }
        assert!(export(&pool, &dir.path().join("missing/out.db"))
            .await
            .is_err());
        let output = dir.path().join("directory.db");
        std::fs::create_dir(&output).unwrap();
        assert!(export(&pool, &output).await.is_err());
        assert!(output.is_dir());
        let file = dir.path().join("export.db");
        export(&pool, &file).await.unwrap();
        let prepared = prepare(&file).await.unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"file").unwrap();
        assert!(replace(&pool, &prepared, &blocked).await.is_err());
        assert_eq!(contents(&pool).await, expected);
        // A write error after deleting existing rows must roll the entire restore back.
        sqlx::query("CREATE TABLE extra(id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO extra VALUES('keep')")
            .execute(&pool)
            .await
            .unwrap();
        let before = contents(&pool).await;
        assert!(replace(&pool, &prepared, &dir.path().join("backups"))
            .await
            .is_err());
        assert_eq!(contents(&pool).await, before);
        let mut connection = pool.acquire().await.unwrap();
        integrity(&mut connection).await.unwrap();
        drop(connection);
        sqlx::query("UPDATE settings SET period_start_day=29")
            .execute(&pool)
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn cancelling_preparation_removes_staged_copy_without_changing_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let pool = database(&path).await;
        let prepared = prepare(&path).await.unwrap();
        let stage = prepared.directory.path().to_path_buf();
        let state = BackupState {
            pending: Mutex::new(Some(prepared)),
        };
        state.pending.lock().unwrap().take();
        assert!(!stage.exists());
        assert!(path.exists());
        let mut conn = pool.acquire().await.unwrap();
        validate(&mut conn).await.unwrap();
    }
    #[tokio::test]
    async fn failed_snapshot_does_not_overwrite_existing_export() {
        let dir = tempfile::tempdir().unwrap();
        let pool = database(&dir.path().join("live.db")).await;
        let file = dir.path().join("existing.db");
        std::fs::write(&file, b"keep existing export").unwrap();
        pool.close().await;
        assert!(export(&pool, &file).await.is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"keep existing export");
    }
    #[tokio::test]
    async fn restore_gate_waits_for_inflight_operations_and_rejects_new_commands() {
        let read = operation().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), operations::exclusive()).await.is_err());
        drop(read);
        let exclusive = operations::exclusive().await;
        assert!(operation().is_err());
        drop(exclusive);
        assert!(operation().is_ok());
    }
}

#[cfg(test)]
mod insurance_backup_tests {
 use super::*;
 use serde_json::json;
 use sqlx::sqlite::SqlitePoolOptions;
 #[tokio::test]
 async fn insurance_backup_preserves_policies_sources_payments_reversals_and_original(){
  use heyday_core::services::insurance as ins;
  let dir=tempfile::tempdir().unwrap();
  let source=SqlitePoolOptions::new().max_connections(1).connect_with(SqliteConnectOptions::new().filename(dir.path().join("source.db")).create_if_missing(true).foreign_keys(true)).await.unwrap();
  MIGRATOR.run(&source).await.unwrap();
  sqlx::raw_sql("UPDATE settings SET currency='THB'; INSERT INTO accounts(id,name,type,opening_balance,current_balance) VALUES('bank','Bank','bank',10000000,10000000); INSERT INTO subscriptions(id,name,account_id,amount,frequency,first_billing_date,is_active) VALUES('sub','Premium','bank',100000,'monthly','2024-01-31',1);").execute(&source).await.unwrap();
  let mut draft=insurance_draft();draft.details.replaces=Some(ins::Source{kind:"subscription".into(),id:"sub".into()});ins::save(&source,draft).await.unwrap();
  ins::pay(&source,ins::RecordPayment{id:"premium".into(),policy_id:"policy".into(),expected_revision:"1".into(),schedule_id:"schedule".into(),due_date:"2024-02-29".into(),date:"2024-02-29".into(),notes:"Receipt".into()}).await.unwrap();
  ins::reverse(&source,ins::Reverse{id:"undo".into(),policy_id:"policy".into(),payment_id:"premium".into(),expected_revision:"2".into()}).await.unwrap();
  ins::pay(&source,ins::RecordPayment{id:"second".into(),policy_id:"policy".into(),expected_revision:"3".into(),schedule_id:"schedule".into(),due_date:"2024-03-31".into(),date:"2024-03-31".into(),notes:String::new()}).await.unwrap();
  let file=dir.path().join("backup.db");export(&source,&file).await.unwrap();let original=std::fs::read(&file).unwrap();
  let prepared=prepare(&file).await.unwrap();
  let target=SqlitePoolOptions::new().max_connections(1).connect_with(SqliteConnectOptions::new().filename(dir.path().join("target.db")).create_if_missing(true).foreign_keys(true)).await.unwrap();MIGRATOR.run(&target).await.unwrap();
  replace(&target,&prepared,&dir.path().join("recovery")).await.unwrap();
  assert_eq!(ins::list(&source).await.unwrap(),ins::list(&target).await.unwrap());
  ins::validate_database(&mut *target.acquire().await.unwrap()).await.unwrap();
  assert_eq!(std::fs::read(file).unwrap(),original);
  assert_eq!(sqlx::query_scalar::<_,i64>("SELECT current_balance FROM accounts WHERE id='bank'").fetch_one(&target).await.unwrap(),9900000);
 }
 fn insurance_draft()->heyday_core::services::insurance::Save{serde_json::from_value(json!({"id":"policy","expected_revision":null,"currency":"THB","details":{"name":"Car cover","insurer":"Insurer","policy_type":"motor","number_suffix":"1234","coverage_start":"2024-01-01","coverage_end":null,"renewal_date":"2027-01-01","coverage_amount":"70000000","deductible":"500000","notes":"","status":"active","status_date":"2024-01-01","asset_ids":[],"cash_value_id":null,"replaces":null},"schedule":{"id":"schedule","effective_from":"2024-01-01","first_date":"2024-01-31","end_date":null,"frequency":"monthly","amount":"100000","account_id":"bank","category_id":"planner-expense-6"}})).unwrap()}
}
