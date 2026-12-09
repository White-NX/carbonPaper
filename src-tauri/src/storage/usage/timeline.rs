//! A bounded projection of the usage ledger for the screenshot timeline.
use super::{
    aggregate, legacy, usage_app_payloads, LiveUsage, StorageState, UsageIdentity, UsageSpan,
    UsageState,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{atomic::AtomicBool, Arc},
};

const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Serialize)]
pub struct TimelineUsage {
    /// Coalesced ranges with known activity, idle or paused observations.
    pub covered: Vec<(i64, i64)>,
    /// Half-open active intervals, with an index into `processes`.
    pub active: Vec<(i64, i64, usize)>,
    pub processes: Vec<String>,
}

fn usage_rows(
    conn: &Connection,
    start_ms: i64,
    end_ms: i64,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<Vec<(UsageSpan, Option<i64>)>, String> {
    let date = |ms| {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|date| date.date_naive().to_string())
            .ok_or_else(|| "Invalid timeline usage timestamp".to_owned())
    };
    // A stored civil date can differ from UTC on either side of midnight.
    // Bound the index scan by date, then filter by actual UTC overlap.
    let first = date(start_ms.saturating_sub(DAY_MS))?;
    let last = date(end_ms.saturating_add(DAY_MS))?;
    let mut stmt = conn.prepare(
        "SELECT i.run_id,i.sequence,i.start_ms,i.end_ms,i.state,c.app_id
         FROM usage_days d CROSS JOIN usage_intervals i INDEXED BY idx_usage_day_time ON i.day_id=d.id
         LEFT JOIN usage_contexts c ON c.id=i.context_id
         WHERE d.date BETWEEN ?1 AND ?2 AND i.start_ms<?4 AND i.end_ms>?3",
    ).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![first, last, start_ms, end_ms], |row| {
            Ok((
                UsageSpan {
                    run_id: row.get(0)?,
                    sequence: row.get(1)?,
                    start_ms: row.get(2)?,
                    end_ms: row.get(3)?,
                    state: UsageState::from_code(row.get(4)?),
                    identity: None,
                },
                row.get(5)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        check()?;
        row.map_err(|e| e.to_string())
    })
    .collect()
}

impl StorageState {
    pub(crate) fn get_timeline_usage(
        &self,
        start_ms: i64,
        end_ms: i64,
        live: LiveUsage,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<TimelineUsage, String> {
        if start_ms >= end_ms || end_ms.saturating_sub(start_ms) > DAY_MS {
            return Err("Invalid timeline usage range".into());
        }
        let generation = self.db_generation();
        let session = self.credential_state.session_marker();
        let check = || {
            self.check_timeline_read(cancelled, session)?;
            if self.db_generation() != generation {
                return Err("USAGE_SOURCE_CHANGED".into());
            }
            Ok(())
        };
        let (rows, payloads, legacy_rows) =
            self.read_timeline_range("timeline.usage", cancelled, session, |conn, check| {
                let rows = usage_rows(conn, start_ms, end_ms, check)?;
                let ids = rows.iter().filter_map(|(_, app)| *app).collect();
                let payloads = usage_app_payloads(conn, ids, check)?;
                Ok((rows, payloads, legacy::rows(conn, start_ms, end_ms)?))
            })?;

        // Resolve each catalog identity once, outside the read transaction.
        let apps = self.open_usage_apps(payloads, &check)?;
        let identities: HashMap<_, _> = apps
            .into_iter()
            .map(|(id, app)| {
                (
                    id,
                    Arc::new(UsageIdentity {
                        app,
                        title: String::new(),
                        url: None,
                        category: String::new(),
                    }),
                )
            })
            .collect();
        let mut observations: Vec<_> = rows
            .into_iter()
            .map(|(mut span, app)| {
                span.identity = app.and_then(|id| identities.get(&id).cloned());
                span
            })
            .collect();
        let mut legacy_apps = HashMap::new();
        for row in legacy_rows {
            check()?;
            let identity = if row.state == UsageState::Active {
                legacy_apps
                    .entry(row.process_name.clone())
                    .or_insert_with(|| {
                        self.protected
                            .process_name(&row.process_name)
                            .ok()
                            .map(|process_name| {
                                Arc::new(UsageIdentity {
                                    app: Arc::new(super::UsageAppIdentity {
                                        process_name,
                                        name: String::new(),
                                        process_path: String::new(),
                                        icon: None,
                                    }),
                                    title: String::new(),
                                    url: None,
                                    category: String::new(),
                                })
                            })
                    })
                    .clone()
            } else {
                None
            };
            observations.push(row.span(identity));
        }
        if live.generation == generation {
            observations.extend(live.spans);
        }
        let result = project(observations, start_ms, end_ms);
        check()?;
        Ok(result)
    }
}

fn project(observations: Vec<UsageSpan>, start_ms: i64, end_ms: i64) -> TimelineUsage {
    let mut process_indices = HashMap::new();
    let mut result = TimelineUsage {
        covered: Vec::new(),
        active: Vec::new(),
        processes: Vec::new(),
    };
    for span in aggregate::normalized(observations, start_ms, end_ms) {
        match (span.state, span.identity) {
            (UsageState::Active, Some(identity)) => {
                let name = &identity.app.process_name;
                let index = *process_indices.entry(name.clone()).or_insert_with(|| {
                    result.processes.push(name.clone());
                    result.processes.len() - 1
                });
                result.active.push((span.start_ms, span.end_ms, index));
            }
            (UsageState::Idle | UsageState::Paused, _) => {}
            _ => continue,
        }
        if let Some((_, end)) = result
            .covered
            .last_mut()
            .filter(|(_, end)| *end == span.start_ms)
        {
            *end = span.end_ms;
        } else {
            result.covered.push((span.start_ms, span.end_ms));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::UsageAppIdentity;

    #[test]
    fn usage_projection_keeps_only_observed_active_intervals_across_checkpoints() {
        let app = Arc::new(UsageIdentity {
            app: Arc::new(UsageAppIdentity {
                process_name: "shellhost.exe".into(),
                name: String::new(),
                process_path: String::new(),
                icon: None,
            }),
            title: String::new(),
            url: None,
            category: String::new(),
        });
        let span = |sequence, start_ms, end_ms, state| UsageSpan {
            run_id: 1,
            sequence,
            start_ms,
            end_ms,
            state,
            identity: (state == UsageState::Active).then(|| Arc::clone(&app)),
        };
        let result = project(
            vec![
                span(0, 1000, 2500, UsageState::Active),
                span(0, 1000, 4000, UsageState::Active),
                span(1, 4000, 9000, UsageState::Idle),
                span(2, 9000, 10000, UsageState::Paused),
                span(3, 10000, 11000, UsageState::Unknown),
                span(4, 5_658_000, 5_660_000, UsageState::Active),
            ],
            1500,
            6_000_000,
        );
        assert_eq!(result.covered, [(1500, 10000), (5_658_000, 5_660_000)]);
        assert_eq!(result.processes, ["shellhost.exe"]);
        assert_eq!(result.active, [(1500, 4000, 0), (5_658_000, 5_660_000, 0)]);
    }

    #[test]
    fn usage_range_reads_the_saved_civil_date_and_filters_utc_overlap() {
        let conn = Connection::open_in_memory().unwrap();
        super::super::initialize(&conn).unwrap();
        let start = DateTime::parse_from_rfc3339("2026-12-02T20:00:00Z")
            .unwrap()
            .timestamp_millis();
        conn.execute("INSERT INTO usage_days VALUES (1,'2026-12-03','{}')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO usage_intervals VALUES (1,1,0,?1,?1+1000,2,NULL),
                                                (1,1,1,?1+1000,?1+2000,1,NULL)",
            [start],
        )
        .unwrap();
        let rows = usage_rows(&conn, start + 1000, start + 1200, &|| Ok(())).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.state, UsageState::Idle);
    }
}
