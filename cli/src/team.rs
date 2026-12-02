//! Read-only Team diagnostics plus the local administrator password bootstrap.
//!
//! Teams and Team keys are created in the administration page at `/admin`.
//! The CLI never creates them, so it only reports what the control plane holds.
use anyhow::{bail, Result};
use clap::Subcommand;
use sag_core::teams::Control;
use serde_json::json;

#[derive(Subcommand)]
pub enum TeamCommand {
    /// 列出全部 Team 及其工作目录。
    List {
        #[arg(long)]
        json: bool,
    },
    /// 列出指定 Team 的 Key（只显示前缀，不显示完整 Key）。
    Keys {
        team_id: String,
        #[arg(long)]
        json: bool,
    },
    /// 管理管理后台的管理员密码。
    AdminPassword {
        #[command(subcommand)]
        action: AdminPasswordCommand,
    },
}

#[derive(Subcommand)]
pub enum AdminPasswordCommand {
    /// 设置或轮换管理员密码，仅在本机执行。
    Set,
    /// 查看管理员密码是否已配置。
    Status,
}

pub fn run(command: &TeamCommand) -> Result<()> {
    let data = sag_protocol::data_dir()?;
    std::fs::create_dir_all(&data)?;
    let control = Control::open(&data)?;
    match command {
        TeamCommand::AdminPassword { action } => match action {
            AdminPasswordCommand::Set => {
                let password = rpassword::prompt_password("管理员密码（至少 10 个字符）：")?;
                let again = rpassword::prompt_password("再次输入管理员密码：")?;
                if password != again {
                    bail!("两次输入的密码不一致");
                }
                control.set_admin_password(&password)?;
                println!("管理员密码已更新。");
            }
            AdminPasswordCommand::Status => {
                if control.admin_password_configured()? {
                    println!("管理员密码：已配置");
                } else {
                    println!("管理员密码：未配置，请执行 sag team admin-password set");
                }
            }
        },
        TeamCommand::List { json } => {
            let teams = control.list_teams()?;
            if *json {
                let values = teams
                    .iter()
                    .map(|team| {
                        json!({
                            "id": team.id,
                            "name": team.name,
                            "root": team.root.to_string_lossy(),
                            "status": team.status,
                            "created_at": team.created_at,
                        })
                    })
                    .collect::<Vec<_>>();
                println!("{}", serde_json::to_string_pretty(&json!({"teams": values}))?);
                return Ok(());
            }
            if teams.is_empty() {
                println!("尚未创建 Team，请在管理后台 /admin 创建。");
                return Ok(());
            }
            for team in teams {
                println!(
                    "{}\t{}\t{}\t{}",
                    team.id,
                    team.name,
                    team.root.to_string_lossy(),
                    match team.status {
                        sag_protocol::teams::TeamStatus::Active => "启用",
                        sag_protocol::teams::TeamStatus::Archived => "已归档",
                    }
                );
            }
        }
        TeamCommand::Keys { team_id, json } => {
            let keys = control.list_keys(team_id)?;
            if *json {
                let values = keys
                    .iter()
                    .map(|key| {
                        json!({
                            "id": key.id,
                            "name": key.name,
                            "prefix": key.prefix,
                            "permissions": {
                                "read": key.permissions.can_read(),
                                "write": key.permissions.can_write(),
                                "delete": key.permissions.can_delete(),
                            },
                            "status": key.status,
                            "created_at": key.created_at,
                            "last_used_at": key.last_used_at,
                        })
                    })
                    .collect::<Vec<_>>();
                println!("{}", serde_json::to_string_pretty(&json!({"keys": values}))?);
                return Ok(());
            }
            if keys.is_empty() {
                println!("该 Team 尚未创建 Key。");
                return Ok(());
            }
            for key in keys {
                println!(
                    "{}\t{}\t{}\t读:{} 写:{} 删:{}\t{}",
                    key.id,
                    key.name,
                    key.prefix,
                    if key.permissions.can_read() { "是" } else { "否" },
                    if key.permissions.can_write() { "是" } else { "否" },
                    if key.permissions.can_delete() { "是" } else { "否" },
                    match key.status {
                        sag_protocol::teams::KeyStatus::Active => "启用",
                        sag_protocol::teams::KeyStatus::Disabled => "已停用",
                        sag_protocol::teams::KeyStatus::Deleted => "已删除",
                    }
                );
            }
        }
    }
    Ok(())
}
