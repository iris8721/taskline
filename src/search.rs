use std::fmt::Write;

#[derive(Clone, Copy)]
pub(crate) enum Metric {
    Count(Option<u64>),
    Percent(Option<f32>),
}

#[derive(Default)]
pub struct Query {
    terms: Vec<Term>,
}

struct Term {
    field: Option<String>,
    value: String,
    negative: bool,
    numeric: Option<(Comparison, f64)>,
    numeric_text: bool,
}

enum Comparison {
    Less,
    AtMost,
    Equal,
    AtLeast,
    Greater,
}

impl Comparison {
    fn test<T: PartialOrd>(&self, value: T, target: T) -> bool {
        match self {
            Self::Less => value < target,
            Self::AtMost => value <= target,
            Self::Equal => value == target,
            Self::AtLeast => value >= target,
            Self::Greater => value > target,
        }
    }
}

fn number(text: &str) -> Option<f64> {
    let text = text
        .strip_suffix('%')
        .or_else(|| text.strip_suffix("/s"))
        .unwrap_or(text);
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let scale = match &text[split..] {
        "" | "b" => 1.,
        "k" | "kb" | "kib" => 1024.,
        "m" | "mb" | "mib" => 1048576.,
        "g" | "gb" | "gib" => 1073741824.,
        _ => return None,
    };
    let value = text[..split].parse::<f64>().ok()? * scale;
    value.is_finite().then_some(value)
}

impl Term {
    fn parse(token: &str) -> Option<Self> {
        let negative = token.starts_with('-') && token.len() > 1;
        let token = &token[usize::from(negative)..];
        let (field, value) = if let Some((key, value)) = token.split_once(':')
            && key.len() > 1
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            (
                Some(
                    match key {
                        "exe" => "name",
                        "mem" => "memory",
                        "net" => "network",
                        "cmd" => "command",
                        other => other,
                    }
                    .to_owned(),
                ),
                value,
            )
        } else {
            (None, token)
        };
        if value.is_empty() {
            return None;
        }
        let numeric = field
            .as_deref()
            .filter(|f| {
                matches!(
                    *f,
                    "cpu"
                        | "memory"
                        | "gpu"
                        | "network"
                        | "read"
                        | "write"
                        | "handles"
                        | "threads"
                        | "pid"
                        | "parent"
                        | "vram"
                        | "shared"
                        | "instances"
                )
            })
            .and_then(|_| {
                let (op, num) = if let Some(n) = value.strip_prefix(">=") {
                    (Comparison::AtLeast, n)
                } else if let Some(n) = value.strip_prefix("<=") {
                    (Comparison::AtMost, n)
                } else if let Some(n) = value.strip_prefix('>') {
                    (Comparison::Greater, n)
                } else if let Some(n) = value.strip_prefix('<') {
                    (Comparison::Less, n)
                } else {
                    (Comparison::Equal, value.trim_start_matches('='))
                };
                Some((op, number(num)?))
            });
        Some(Self {
            field,
            value: value.into(),
            negative,
            numeric,
            numeric_text: value.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
        })
    }

    fn applies_to(&self, key: &str) -> bool {
        self.field
            .as_ref()
            .is_none_or(|field| field.eq_ignore_ascii_case(key))
    }

    fn accepts(&self, key: &str, value: &str) -> bool {
        if value.is_empty() || !self.applies_to(key) {
            return false;
        }
        if let Some((op, target)) = &self.numeric {
            return number(value).is_some_and(|n| op.test(n, *target));
        }
        self.contains(key, value)
    }

    fn contains(&self, key: &str, value: &str) -> bool {
        if key == "pid" || key == "parent" {
            return value == self.value;
        }
        if self.value.is_ascii() {
            value
                .as_bytes()
                .windows(self.value.len())
                .any(|s| s.eq_ignore_ascii_case(self.value.as_bytes()))
        } else {
            value.to_lowercase().contains(&self.value)
        }
    }

    fn accepts_metric(&self, key: &str, metric: Metric, scratch: &mut String) -> bool {
        if !self.applies_to(key) {
            return false;
        }
        if let Some((op, target)) = &self.numeric {
            return match metric {
                Metric::Count(n) => n.is_some_and(|n| op.test(n as f64, *target)),
                Metric::Percent(n) => n.is_some_and(|n| op.test(n, *target as f32)),
            };
        }
        scratch.clear();
        match metric {
            Metric::Count(Some(n)) => write!(scratch, "{n}"),
            Metric::Percent(Some(n)) => write!(scratch, "{n}"),
            _ => return false,
        }
        .expect("writing to a String cannot fail");
        self.contains(key, scratch)
    }
}

impl Query {
    pub fn valid_rule(text: &str) -> bool {
        if text.trim().is_empty()
            || text.encode_utf16().count() > 512
            || text.contains('\0')
            || !text.matches('"').count().is_multiple_of(2)
        {
            return false;
        }
        let query = Self::parse(text);
        if query.is_empty()
            || query.terms.iter().any(|term| match term.field.as_deref() {
                None | Some("name" | "user" | "path" | "publisher" | "command" | "status") => false,
                Some(
                    "pid" | "parent" | "memory" | "cpu" | "gpu" | "vram" | "shared" | "network"
                    | "read" | "write" | "threads" | "handles",
                ) => term.numeric.is_none(),
                _ => true,
            })
        {
            return false;
        }
        let mut quoted = false;
        let mut last = None;
        for c in text.chars().chain([' ']) {
            if c == '"' {
                quoted = !quoted;
            } else if c.is_whitespace() && !quoted {
                if last == Some(':') {
                    return false;
                }
                last = None;
            } else {
                last = Some(c);
            }
        }
        true
    }
    pub fn parse(text: &str) -> Self {
        let mut terms = Vec::new();
        let mut token = String::new();
        let mut quoted = false;
        for ch in text.trim().chars().flat_map(char::to_lowercase) {
            if ch == '"' {
                quoted = !quoted;
            } else if ch.is_whitespace() && !quoted {
                if let Some(term) = Term::parse(&token) {
                    terms.push(term);
                }
                token.clear();
            } else {
                token.push(ch);
            }
        }
        if let Some(term) = Term::parse(&token) {
            terms.push(term);
        }
        Self { terms }
    }
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
    pub fn commands(&self) -> bool {
        self.terms
            .iter()
            .any(|t| t.field.as_deref() == Some("command"))
    }
    pub fn matches(&self, fields: &[(&str, &str)]) -> bool {
        self.matches_metrics(fields, &[])
    }

    pub(crate) fn matches_metrics(
        &self,
        fields: &[(&str, &str)],
        metrics: &[(&str, Metric)],
    ) -> bool {
        let mut scratch = String::new();
        self.terms.iter().all(|term| {
            let found = (term.numeric.is_none() || metrics.is_empty())
                && fields.iter().any(|&(key, value)| term.accepts(key, value))
                || (term.numeric.is_some() || term.numeric_text)
                    && metrics
                        .iter()
                        .any(|&(key, metric)| term.accepts_metric(key, metric, &mut scratch));
            term.negative != found
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terms_apply_to_the_same_row_and_absent_fields_do_not_match() {
        let row = [
            ("name", "Editor.exe"),
            ("pid", "5151"),
            ("path", r"C:\Program Files\Desk\Editor.exe"),
            ("publisher", "A & B"),
            ("user", ""),
        ];
        assert!(
            Query::parse(
                r#"name:EDITOR path:"C:\Program Files\Desk\" publisher:"A & B" -user:admin"#
            )
            .matches(&row)
        );
        assert!(!Query::parse("name:editor pid:51").matches(&row));
        assert!(!Query::parse("user:admin").matches(&row));
        assert!(Query::parse(r#""C:\Program Files" -pid:9"#).matches(&row));
        assert!(!Query::parse("editor -publisher:\"A & B\"").matches(&row));
    }
    #[test]
    fn highlight_rules_reject_incomplete_predicates() {
        for input in [
            "",
            "name:",
            "cpu:>foo",
            "cpu:50%%",
            "name:\"open",
            "name:app pid:",
            "unknown:a",
        ] {
            assert!(!Query::valid_rule(input), "{input}");
        }
        assert!(Query::valid_rule(
            "cpu:>50% -name:idle publisher:\"Example Corp\""
        ));
    }
    #[test]
    fn metric_filters_preserve_decimal_percentages_and_unscoped_text_search() {
        use Metric::{Count, Percent};
        let metrics = [
            ("pid", Count(Some(5151))),
            ("cpu", Percent(Some(12.1))),
            ("gpu", Percent(None)),
            ("memory", Count(Some(1048576))),
        ];
        let matches = |q| Query::parse(q).matches_metrics(&[], &metrics);
        assert!(matches("cpu:12.1% -cpu:>12.1 mem:1MiB -gpu:0"));
        assert!(!matches("gpu:<=1"));
        assert!(matches("5151 048 2.1"));
        assert!(!matches("51"));
        assert!(!matches("pid:51"));
    }

    #[test]
    fn filters_numeric_resource_units_without_lexicographic_comparisons() {
        let row = [
            ("cpu", "12.25"),
            ("memory", "1048576"),
            ("network", "4096"),
            ("gpu", ""),
        ];
        assert!(Query::parse("cpu:>9% mem:>=1MiB net:4KiB/s").matches(&row));
        assert!(!Query::parse("memory:>1mb").matches(&row));
        assert!(!Query::parse("gpu:0").matches(&row));
    }
}
