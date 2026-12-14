use crate::search::Query;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Kind {
    Started,
    Exited,
    Debugged,
    Suspended,
    Partial,
    Efficiency,
    Elevated,
    UiAccess,
    Subsystem,
    Packaged,
    Managed,
    Wow64,
    Job,
    Background,
    Protected,
    System,
    Service,
    Own,
    Custom,
}

impl Kind {
    pub const fn bit(self) -> u32 {
        1 << self as u8
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Started => "New process",
            Self::Exited => "Exited process",
            Self::Debugged => "Being debugged",
            Self::Suspended => "Suspended",
            Self::Partial => "Partially suspended",
            Self::Efficiency => "Efficiency mode",
            Self::Elevated => "Elevated",
            Self::UiAccess => "UIAccess",
            Self::Subsystem => "Subsystem process",
            Self::Packaged => "Packaged app",
            Self::Managed => ".NET process",
            Self::Wow64 => "32-bit (WOW64)",
            Self::Job => "In a job",
            Self::Background => "Background job",
            Self::Protected => "Protected process",
            Self::System => "Local System",
            Self::Service => "Hosts a service",
            Self::Own => "Current user",
            Self::Custom => "Custom rule",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    pub kind: Kind,
    pub enabled: bool,
    pub color: u32,
    pub query: String,
}
impl Rule {
    pub fn label(&self) -> &str {
        if self.kind == Kind::Custom {
            &self.query
        } else {
            self.kind.label()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Highlighting {
    pub duration_ms: u32,
    pub rules: Vec<Rule>,
}

impl Highlighting {
    pub fn normalize(&mut self) {
        self.duration_ms = self.duration_ms.min(30_000);
        let mut seen = 0u32;
        let mut custom = 0;
        self.rules.retain_mut(|rule| {
            rule.color &= 0xffffff;
            if rule.kind == Kind::Custom {
                if custom == 128 || !Query::valid_rule(&rule.query) {
                    return false;
                }
                custom += 1;
                return true;
            }
            if seen & rule.kind.bit() != 0 {
                return false;
            }
            seen |= rule.kind.bit();
            true
        });
        self.rules.extend(
            Self::default()
                .rules
                .into_iter()
                .filter(|r| seen & r.kind.bit() == 0),
        );
    }
}

#[derive(Clone)]
pub struct Mark {
    pub color: u32,
    pub reason: Arc<str>,
    pub rank: usize,
}

struct Match {
    kind: Kind,
    query: Option<Query>,
    mark: Mark,
}
pub struct Palette {
    rules: Vec<Match>,
    pub duration: u64,
}

impl Palette {
    pub fn compile(settings: &Highlighting) -> Self {
        let rules = settings
            .rules
            .iter()
            .filter(|r| r.enabled)
            .enumerate()
            .map(|(rank, r)| {
                let query = (r.kind == Kind::Custom).then(|| Query::parse(&r.query));
                let reason = if query.is_some() {
                    format!("Rule: {}", r.query).into()
                } else {
                    Arc::from(r.label())
                };
                Match {
                    kind: r.kind,
                    query,
                    mark: Mark {
                        color: r.color,
                        reason,
                        rank,
                    },
                }
            })
            .collect();
        Self {
            rules,
            duration: settings.duration_ms as u64,
        }
    }
    pub fn commands(&self) -> bool {
        self.rules
            .iter()
            .any(|r| r.query.as_ref().is_some_and(Query::commands))
    }
    pub fn mark(&self, flags: u32, mut matches: impl FnMut(&Query) -> bool) -> Option<Mark> {
        self.rules
            .iter()
            .find(|r| match &r.query {
                Some(q) => matches(q),
                None => flags & r.kind.bit() != 0,
            })
            .map(|r| r.mark.clone())
    }
}
impl Default for Highlighting {
    fn default() -> Self {
        use Kind::*;
        let rules = [
            (Started, 0xbfeec3, true),
            (Exited, 0xf7c6c6, true),
            (Debugged, 0xe4d8fa, true),
            (Suspended, 0xdddddd, true),
            (Partial, 0xededed, false),
            (Efficiency, 0xe3f4d2, true),
            (Protected, 0xd9dce8, false),
            (Elevated, 0xffdfaf, true),
            (UiAccess, 0xffe4c3, true),
            (Subsystem, 0xbfe2ff, true),
            (Packaged, 0xfae5ef, true),
            (Managed, 0xf2f8ce, true),
            (Wow64, 0xeedcce, false),
            (Job, 0xf3dfd0, false),
            (Background, 0xe0ebe3, false),
            (Service, 0xe1f6fa, true),
            (System, 0xe1ecfc, true),
            (Own, 0xfffbe1, true),
        ]
        .into_iter()
        .map(|(kind, color, enabled)| Rule {
            kind,
            color,
            enabled,
            query: String::new(),
        })
        .collect();
        Self {
            duration_ms: 1500,
            rules,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_custom_rules_do_not_displace_valid_saved_filters() {
        let rule = |query: &str| Rule {
            kind: Kind::Custom,
            enabled: true,
            query: query.into(),
            color: 0,
        };
        let mut settings = Highlighting {
            duration_ms: 1500,
            rules: vec![rule("name:"); 128],
        };
        settings.rules.push(rule("cmd:--test"));
        settings.normalize();
        assert!(Palette::compile(&settings).commands());
    }
}
