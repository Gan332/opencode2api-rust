//! Sticky, service-wide model rotation with persistent state.

use crate::config::{is_sota, RotationConfig};
use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use time::OffsetDateTime;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub request: String,
    pub alias: String,
    pub model: String,
    pub number: i64,
    pub outcome: String,
}

impl Default for Attempt {
    fn default() -> Self {
        Self {
            time: OffsetDateTime::now_utc(),
            request: String::new(),
            alias: String::new(),
            model: String::new(),
            number: 0,
            outcome: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Switch {
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    pub from: String,
    pub to: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub alias: String,
    pub order: Vec<String>,
    pub current: String,
    pub generation: u64,
    pub paused: HashMap<String, OffsetDateTime>,
    pub available: HashMap<String, bool>,
    pub switches: Vec<Switch>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub groups: Vec<Group>,
    pub attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub persistence_error: String,
    pub first_output_seconds: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Token {
    pub group: String,
    pub model: String,
    pub generation: u64,
}

struct Inner {
    state: Snapshot,
    cfg: RotationConfig,
}

pub struct Manager {
    path: String,
    inner: Mutex<Inner>,
}

impl Manager {
    pub fn new(path: &str, cfg: RotationConfig) -> Result<Self> {
        let mut state = Snapshot::default();
        if !path.is_empty() {
            match std::fs::read(path) {
                Ok(data) => {
                    state = serde_json::from_slice(&data)
                        .map_err(|error| anyhow!("invalid rotation state: {error}"))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if !state.groups.is_empty()
            && (state.groups.len() != 2
                || state.groups[0].id != "sota"
                || state.groups[1].id != "sweet")
        {
            bail!("invalid rotation groups");
        }
        let manager = Self {
            path: path.to_string(),
            inner: Mutex::new(Inner {
                state,
                cfg: RotationConfig::default(),
            }),
        };
        manager.configure(cfg);
        if !manager.inner.lock().state.persistence_error.is_empty() {
            bail!("cannot persist rotation state");
        }
        Ok(manager)
    }

    pub fn configure(&self, mut cfg: RotationConfig) {
        cfg.defaults();
        let mut inner = self.inner.lock();
        let configured = [cfg.sota.clone(), cfg.sweet.clone()];
        for (index, group_cfg) in configured.into_iter().enumerate() {
            while inner.state.groups.len() <= index {
                let id = if index == 0 { "sota" } else { "sweet" };
                inner.state.groups.push(Group {
                    id: id.to_string(),
                    ..Default::default()
                });
            }
            let previous = if index == 0 {
                inner.cfg.sota.clone()
            } else {
                inner.cfg.sweet.clone()
            };
            let group = &mut inner.state.groups[index];
            let mut order = group.order.clone();
            if order.is_empty() || previous.order != group_cfg.order {
                order = group_cfg.order.clone();
                for model in &group.order {
                    if !order.contains(model) {
                        order.push(model.clone());
                    }
                }
            }
            let changed = order != group.order || group.alias != group_cfg.alias;
            if changed {
                group.generation += 1;
            }
            group.order = order;
            group.alias = group_cfg.alias;
            if !group.order.contains(&group.current) && !group.order.is_empty() {
                group.current = group.order[0].clone();
                group.generation += 1;
            }
        }
        inner.cfg = cfg;
        inner.state.first_output_seconds = inner.cfg.first_output_seconds;
        save(&self.path, &mut inner.state);
    }

    pub fn sync(&self, available: &HashMap<String, bool>) {
        let mut inner = self.inner.lock();
        let mut changed = false;
        for group in &mut inner.state.groups {
            group.available.clear();
            for model in available.keys() {
                if is_sota(model) == (group.id == "sota") {
                    group.available.insert(model.clone(), true);
                }
            }
            let mut added: Vec<String> = group
                .available
                .keys()
                .filter(|model| !group.order.contains(model))
                .cloned()
                .collect();
            added.sort();
            if group.order.is_empty() {
                if let Some(index) = added.iter().position(|model| model == "glm-5.3-flash") {
                    let preferred = added.remove(index);
                    added.insert(0, preferred);
                }
            }
            if !added.is_empty() {
                group.order.extend(added);
                changed = true;
            }
            if group.current.is_empty() && !group.order.is_empty() {
                group.current = group.order[0].clone();
                group.generation += 1;
                changed = true;
            }
        }
        if changed {
            save(&self.path, &mut inner.state);
        }
    }

    pub fn group_id(&self, alias: &str) -> String {
        let inner = self.inner.lock();
        inner
            .state
            .groups
            .iter()
            .find(|group| group.alias == alias)
            .map(|group| group.id.clone())
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock();
        serde_json::from_value(serde_json::to_value(&inner.state).unwrap_or_default())
            .unwrap_or_default()
    }

    pub fn select(&self, id: &str, visited: &BTreeSet<String>) -> Option<Token> {
        let mut inner = self.inner.lock();
        let index = inner.state.groups.iter().position(|group| group.id == id)?;
        let mut switched = false;
        let result = {
            let group = &mut inner.state.groups[index];
            if group.order.is_empty() {
                None
            } else {
                let start = group
                    .order
                    .iter()
                    .position(|model| model == &group.current)
                    .unwrap_or(0);
                let mut found = None;
                for offset in 0..group.order.len() {
                    let model = group.order[(start + offset) % group.order.len()].clone();
                    if visited.contains(&model) || !model_usable(group, &model) {
                        continue;
                    }
                    if !model_usable(group, &group.current) {
                        switch(group, &model, "当前模型暂停或已下架");
                        switched = true;
                    }
                    found = Some(Token {
                        group: group.id.clone(),
                        model,
                        generation: group.generation,
                    });
                    break;
                }
                found
            }
        };
        if switched {
            save(&self.path, &mut inner.state);
        }
        result
    }

    pub fn fail(&self, token: &Token, pause: Duration, reason: &str) {
        let mut inner = self.inner.lock();
        let Some(index) = inner
            .state
            .groups
            .iter()
            .position(|group| group.id == token.group)
        else {
            return;
        };
        {
            let group = &mut inner.state.groups[index];
            let until = OffsetDateTime::now_utc() + time::Duration::seconds(pause.as_secs() as i64);
            if group
                .paused
                .get(&token.model)
                .map(|current| until > *current)
                .unwrap_or(true)
            {
                group.paused.insert(token.model.clone(), until);
            }
            if group.current == token.model && group.generation == token.generation {
                let start = group
                    .order
                    .iter()
                    .position(|model| model == &token.model)
                    .unwrap_or(0);
                let mut next = token.model.clone();
                for offset in 1..group.order.len() {
                    let model = group.order[(start + offset) % group.order.len()].clone();
                    if model_usable(group, &model) {
                        next = model;
                        break;
                    }
                }
                switch(group, &next, reason);
            }
        }
        save(&self.path, &mut inner.state);
    }

    pub fn manual(&self, id: &str, model: &str) -> Result<()> {
        let mut inner = self.inner.lock();
        let Some(index) = inner.state.groups.iter().position(|group| group.id == id) else {
            bail!("请选择该组当前可用的 Go 模型");
        };
        let group = &mut inner.state.groups[index];
        if !group.order.iter().any(|item| item == model)
            || !group.available.get(model).copied().unwrap_or(false)
        {
            bail!("请选择该组当前可用的 Go 模型");
        }
        group.paused.remove(model);
        switch(group, model, "管理员手动切换");
        save(&self.path, &mut inner.state);
        if !inner.state.persistence_error.is_empty() {
            bail!("轮转状态保存失败");
        }
        Ok(())
    }

    pub fn record(&self, mut attempt: Attempt) {
        let mut inner = self.inner.lock();
        attempt.time = OffsetDateTime::now_utc();
        inner.state.attempts.push(attempt);
        if inner.state.attempts.len() > 100 {
            let excess = inner.state.attempts.len() - 100;
            inner.state.attempts.drain(0..excess);
        }
        save(&self.path, &mut inner.state);
    }
}

fn model_usable(group: &Group, model: &str) -> bool {
    if !group.available.get(model).copied().unwrap_or(false) {
        return false;
    }
    match group.paused.get(model) {
        Some(until) => OffsetDateTime::now_utc() >= *until,
        None => true,
    }
}

fn switch(group: &mut Group, to: &str, reason: &str) {
    let from = group.current.clone();
    group.current = to.to_string();
    group.generation += 1;
    if from == to {
        return;
    }
    group.switches.push(Switch {
        time: OffsetDateTime::now_utc(),
        from,
        to: to.to_string(),
        reason: reason.to_string(),
    });
    if group.switches.len() > 30 {
        let excess = group.switches.len() - 30;
        group.switches.drain(0..excess);
    }
}

fn save(path: &str, state: &mut Snapshot) {
    if path.is_empty() {
        return;
    }
    state.persistence_error.clear();
    let result = serde_json::to_vec_pretty(&*state)
        .map_err(anyhow::Error::from)
        .and_then(|data| crate::config::save_bytes_atomic(path, &data));
    if result.is_err() {
        state.persistence_error = "轮转状态写入失败，请检查磁盘空间和文件权限".into();
    }
}
