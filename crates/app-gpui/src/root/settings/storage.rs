use super::*;

pub(in crate::root) fn format_storage_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024. && unit < UNITS.len() - 1 { value /= 1024.; unit += 1; }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

impl RootView {
    pub(in crate::root) fn export_diagnostics(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("diagnostics.export");
        let dest = match &self.export_dest {
            Some(path) => path.clone(),
            None => {
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                hisyocode_core::sys::home_dir()
                    .join(".hisyocode")
                    .join("exports")
                    .join(stamp.to_string())
            }
        };
        if self.desktop_services {
            self.local_jobs.push(("diagnostics.export", Box::new(move || {
                hisyocode_core::dlog::export(&dest)?;
                Ok(Box::new(move |root| {
                    root.last_export = Some(dest);
                    Ok(())
                }))
            })));
            return Ok(());
        }
        hisyocode_core::dlog::export(&dest)?;
        self.last_export = Some(dest);
        Ok(())
    }
}

impl RootView {
    fn service_spec(&self) -> Result<hisyocode_core::remote::resident::Spec, String> {
        let program = crate::settings::find_server_bin()
            .ok_or_else(|| "hisyocode-server が見つかりません".to_string())?;
        Ok(hisyocode_core::remote::resident::Spec::new(
            program,
            hisyocode_core::remote::resident::DEFAULT_BIND.to_string(),
            crate::settings::default_pairing_file(),
        ))
    }

    pub(in crate::root) fn install_service(&mut self) -> Result<(), String> {
        let spec = self.service_spec()?;
        let status = hisyocode_core::remote::resident::install(&hisyocode_core::sys::home_dir(), &spec)?;
        if !self.settings.open || self.settings.page() != crate::settings::Page::Connection {
            self.fill.note(status.message.clone());
        }
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn remove_service(&mut self) -> Result<(), String> {
        let status = hisyocode_core::remote::resident::remove(&hisyocode_core::sys::home_dir())?;
        if !self.settings.open || self.settings.page() != crate::settings::Page::Connection {
            self.fill.note(format!("常駐: {}", status.message));
        }
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn refresh_service(&mut self) -> Result<(), String> {
        let status = hisyocode_core::remote::resident::status(&hisyocode_core::sys::home_dir());
        self.fill.note(format!("常駐: {}", status.message));
        self.last_service = Some(status);
        self.palette.close();
        Ok(())
    }

    pub fn service_label(&self) -> String {
        self.last_service.as_ref().map_or_else(
            || hisyocode_core::remote::resident::status(&hisyocode_core::sys::home_dir()).label(),
            |status| status.message.clone(),
        )
    }

    pub(in crate::root) fn prune_storage(&mut self) -> Result<(), String> {
        let supervisor = self.live.supervisor_handle().ok_or("履歴を整理できません")?;
        let now = self.sidebar.now_ms.max(1);
        self.manual_command("events.prune", move || {
            supervisor.prune_events(
                &hisyocode_core::sys::home_dir(), now, hisyocode_core::events::Retention::default(),
            )
        }, |root, dropped| {
            root.fill.note(format!("古い記録を消しました: {dropped} 件"));
            root.last_prune = Some(dropped);
            root.palette.close();
            Ok(())
        })
    }
}
