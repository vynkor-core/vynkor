//! Event-type patterns for subscriptions and the per-plugin subscribe
//! allowlist.
//!
//! A pattern is an event type in which `*` stands for any run of
//! characters (dots included): `*` is everything, `plugin.mqtt.*` is every
//! mqtt event, `plugin.*.stt_speech_started` is that event from any stt
//! provider.

/// `pattern` matches the concrete `event_type`.
pub fn matches(pattern: &str, event_type: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == event_type;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !event_type.starts_with(first) || event_type.len() < first.len() + last.len() {
        return false;
    }
    if !event_type[first.len()..].ends_with(last) {
        return false;
    }
    let mut rest = &event_type[first.len()..event_type.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// The allowed pattern `allowed` covers every type the requested
/// subscription `requested` (itself possibly a pattern) could deliver.
/// Conservative for patterns: a requested pattern is covered only by `*`,
/// by the identical pattern, or by a trailing-`*` prefix it extends.
pub fn covers(allowed: &str, requested: &str) -> bool {
    if allowed == "*" || allowed == requested {
        return true;
    }
    if !requested.contains('*') {
        return matches(allowed, requested);
    }
    match allowed.strip_suffix('*') {
        Some(prefix) if !prefix.contains('*') => requested.starts_with(prefix),
        _ => false,
    }
}

/// Subscriptions every plugin may make without being granted them: kernel
/// `system.*` events and its own `plugin.<id>.*` events.
pub fn default_allowed(plugin_id: &str) -> [String; 2] {
    ["system.*".to_string(), format!("plugin.{plugin_id}.*")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        assert!(matches("*", "plugin.x.y"));
        assert!(matches("plugin.mqtt.*", "plugin.mqtt.message"));
        assert!(!matches("plugin.mqtt.*", "plugin.mqttx.message"));
        assert!(!matches("plugin.mqtt.*", "plugin.mqtt"));
        assert!(matches(
            "plugin.*.stt_speech_started",
            "plugin.whisper.stt_speech_started"
        ));
        assert!(!matches(
            "plugin.*.stt_speech_started",
            "plugin.whisper.stt_speech_ended"
        ));
        assert!(matches("a*b*c", "a-b-c"));
        assert!(!matches("a*b*c", "a-c-b"));
        assert!(!matches("ab*ba", "aba"));
        assert!(matches("alarm.fired", "alarm.fired"));
        assert!(!matches("alarm.fired", "alarm.fired2"));
    }

    #[test]
    fn covering() {
        assert!(covers("*", "*"));
        assert!(!covers("plugin.mqtt.*", "*"));
        assert!(covers("plugin.mqtt.*", "plugin.mqtt.message"));
        assert!(covers("plugin.mqtt.*", "plugin.mqtt.*"));
        assert!(covers("plugin.*", "plugin.mqtt.*"));
        assert!(!covers("plugin.mqtt.message", "plugin.mqtt.*"));
        assert!(!covers("plugin.*.x", "plugin.*"));
        assert!(covers("plugin.*.x", "plugin.*.x"));
        assert!(!covers("system.*", "plugin.telegram.new_message"));
    }
}
