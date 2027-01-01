// Keys by tmux name, run by the user's bindings (or sent with send-keys
// -K); a binding's commands, some run here (prompts, copy mode); and
// tmux command-line words.
use crate::panes::Panes;
use super::proto::quote;
use super::{Client, Req};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    command: String,
    repeat: bool,
}

pub(super) fn changes_bindings(command: &str) -> bool {
    // Prompt templates quote every word, including the command name.
    let first = command.split_whitespace().next().unwrap_or_default().trim_matches(['\'', '"']);
    matches!(first, "source" | "source-file" | "bind" | "bind-key" | "unbind" | "unbind-key")
}

impl Client {
    pub(super) fn switch_pending(&self) -> bool {
        self.reqs.iter().rev().any(|r| matches!(r, Req::MaySwitch | Req::Repeat | Req::User | Req::TabCommands(_)))
    }

    /// A key typed, by its tmux name ("a", "C-a", "M-Enter", "F1").
    pub(super) fn key_name(&mut self, name: &str) {
        if !self.after_switch.is_empty() {
            self.after_switch.push(super::prompt::Input::Key(name.into()));
            return;
        }
        if self.message.take().is_some() {
            self.rebuild_decor();
        }
        if self.prompt.is_some() {
            self.prompt_key(name);
            return;
        }
        // tmux acknowledges send-keys before announcing the new pane. A
        // subsequent reply puts local actions after that announcement even
        // when the two arrive in different reads. Ordinary keys go straight
        // to tmux, which already processes them in order.
        let binding = self.bindings.get(&(self.table.clone(), name.to_string())).cloned();
        let local = binding.as_ref().is_some_and(|b|
            matches!(b.command.split_whitespace().next(), Some("copy-mode" | "command-prompt" | "confirm-before")));
        // Even a plain 'q' is local if we just switched into copy mode.
        if self.switch_pending() && (local || self.panes.values().any(|p| p.copy.is_some())) {
            self.send("display-message -p '#{pane_id}'", Req::ResumeKeys);
            self.after_switch.push(super::prompt::Input::Key(name.into()));
            return;
        }
        let copy = self.active_pane().filter(|id| self.panes.get(id).is_some_and(|p| p.copy.is_some()));
        if copy.is_none() {
            self.scroll_to_bottom();
        }
        let table = std::mem::replace(&mut self.table, "root".into());
        let repeating = self.repeating.take();
        // A pane in copy mode takes keys by copy mode's table (as tmux puts
        // its client in the pane mode's table), the prefix aside; keys it
        // doesn't bind do nothing.
        if let (Some(id), "root") = (copy, table.as_str()) {
            if name == self.styles.prefix || name == self.styles.prefix2 {
                self.table = "prefix".into();
                self.send(&format!("send-keys -K {}", quote(name)), Req::Ignore);
                return;
            }
            let t = if self.copy_opts.vi { "copy-mode-vi" } else { "copy-mode" };
            if let Some(binding) = self.bindings.get(&(t.to_string(), name.to_string())).cloned() {
                self.run_commands(&binding.command, Some(id));
            }
            return;
        }
        let is_prefix = name == self.styles.prefix || name == self.styles.prefix2;
        if table == "root" && binding.is_none() && is_prefix {
            self.table = "prefix".into();
            self.send(&format!("send-keys -K {}", quote(name)), Req::Ignore);
            return;
        }
        // tmux 3.8 drops a special key (an arrow, PageUp, F5) sent with
        // send-keys -K: it looks the key up for the pane with -K's flag
        // still on it (fixed after 3.8). With no binding tmux would only
        // pass it to the pane, so it goes there without -K.
        let unbound = table == "root" && binding.is_none() && !self.bindings.contains_key(&("root".to_string(), "Any".to_string()));
        let was_repeating = repeating.is_some();
        self.repeating = repeating.filter(|t| self.bindings.get(&(t.clone(), name.to_string())).is_some_and(|b| b.repeat));
        if unbound && is_special_key(name) {
            let k = quote(name);
            if self.repeating.is_some() {
                // tmux owns the repeat deadline. Test the live table
                // there, in command order, without another round trip.
                self.send(&format!("if -F '#{{client_prefix}}' {{ send-keys -K {k} }} {{ send-keys {k} }}"), Req::Repeat);
                return;
            }
            if was_repeating {
                // Bypassing -K also skips tmux's normal end of repeat.
                self.send("switch-client -T root", Req::Ignore);
            }
            // Let tmux resolve the active pane in command order. A previous
            // binding may have switched it before we get the notification.
            self.send(&format!("send-keys {k}"), Req::Ignore);
            return;
        }
        let reload = binding.as_ref().is_some_and(|b| changes_bindings(&b.command));
        if let Some(Binding { command: cmd, repeat }) = binding {
            let (word, rest) = cmd.split_once(' ').unwrap_or((cmd.as_str(), ""));
            let leave_table = |c: &mut Client| {
                if table != "root" {
                    c.send("switch-client -T root", Req::Ignore);
                }
            };
            match word {
                "command-prompt" => {
                    leave_table(self);
                    self.open_command_prompt(&tokens(rest), None);
                    return;
                }
                "copy-mode" => {
                    leave_table(self);
                    if let Some(id) = self.active_pane() {
                        self.copy_mode_command(id, &tokens(rest));
                    }
                    return;
                }
                "confirm-before" => {
                    leave_table(self);
                    self.open_confirm(rest);
                    return;
                }
                "choose-tree" | "choose-window" | "choose-session" | "choose-client" | "choose-buffer" | "display-menu" | "display-popup" | "display-panes" | "customize-mode"
                | "clock-mode" | "find-window" => {
                    leave_table(self);
                    self.message = Some(format!("{word}: not shown in control mode yet"));
                    self.rebuild_decor();
                    return;
                }
                "switch-client" => {
                    let words = tokens(rest);
                    if let Some(i) = words.iter().position(|w| w == "-T") {
                        if let Some(t) = words.get(i + 1) {
                            self.table = t.clone();
                        }
                    }
                }
                _ => {}
            }
            if repeat && table != "root" {
                self.repeating = Some(table);
            }
        }
        let req = if unbound && self.repeating.is_none() { Req::Ignore } else { Req::MaySwitch };
        self.send(&format!("send-keys -K {}", quote(name)), req);
        if reload {
            self.send("list-keys", Req::Keys);
        }
    }

    /// Run a key binding's commands for a pane in copy mode: copy mode's
    /// own (send-keys -X, command-prompt, copy-mode) here, the rest in tmux.
    pub(super) fn run_commands(&mut self, cmd: &str, copy: Option<u32>) {
        let words = tokens(cmd);
        for c in words.split(|w| w == ";") {
            if !c.is_empty() {
                self.run_command(c, copy);
            }
        }
    }

    pub(super) fn run_command(&mut self, w: &[String], copy: Option<u32>) {
        let in_copy = copy.filter(|id| self.panes.get(id).is_some_and(|p| p.copy.is_some()));
        match w[0].as_str() {
            "send-keys" | "send" => {
                let (mut x, mut f, mut n) = (false, false, None);
                let mut i = 1;
                while i < w.len() && w[i].starts_with('-') && w[i].len() > 1 && w[i] != "--" {
                    let fl = &w[i][1..];
                    for (j, ch) in fl.char_indices() {
                        match ch {
                            'X' => x = true,
                            'F' => f = true,
                            'N' | 't' | 'c' => {
                                let v = if j + 1 < fl.len() {
                                    fl[j + 1..].to_string()
                                } else {
                                    i += 1;
                                    w.get(i).cloned().unwrap_or_default()
                                };
                                if ch == 'N' {
                                    n = v.parse::<u32>().ok();
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
                if w.get(i).is_some_and(|a| a == "--") {
                    i += 1;
                }
                let args = &w[i.min(w.len())..];
                if let Some(id) = in_copy {
                    if x {
                        if let Some((cmd, rest)) = args.split_first() {
                            self.copy_command(id, cmd, rest, f, n);
                        }
                        return;
                    }
                    if args.is_empty() {
                        // send-keys -N: the count for the next command.
                        if let Some(n) = n {
                            self.with_copy(id, |m, _| m.prefix = n.max(1));
                        }
                        return;
                    }
                }
                if x {
                    return; // not in a mode: tmux would refuse it
                }
                self.send(&join_words(w), Req::User);
            }
            "command-prompt" => self.open_command_prompt(&w[1..], in_copy),
            "copy-mode" => {
                if let Some(id) = copy.or(self.active_pane()) {
                    self.copy_mode_command(id, &w[1..]);
                }
            }
            _ => self.send(&join_words(w), Req::User),
        }
    }
}

// Words as a tmux command line.
pub(super) fn join_words(w: &[String]) -> String {
    w.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
}

// tmux command-line words: quotes and backslashes resolved, {...} blocks
// as one word (their inside).
pub(super) fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = s.chars().peekable();
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        let Some(&c) = it.peek() else { break };
        let mut w = String::new();
        if c == '{' {
            it.next();
            let mut depth = 1;
            for c in it.by_ref() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                w.push(c);
            }
            out.push(w.trim().to_string());
            continue;
        }
        while let Some(&c) = it.peek() {
            if c.is_whitespace() {
                break;
            }
            it.next();
            match c {
                '\'' => {
                    for c in it.by_ref() {
                        if c == '\'' {
                            break;
                        }
                        w.push(c);
                    }
                }
                '"' => {
                    while let Some(c) = it.next() {
                        match c {
                            '"' => break,
                            '\\' => {
                                if let Some(n) = it.next() {
                                    w.push(n);
                                }
                            }
                            c => w.push(c),
                        }
                    }
                }
                '\\' => {
                    if let Some(n) = it.next() {
                        w.push(n);
                    }
                }
                c => w.push(c),
            }
        }
        out.push(w);
    }
    out
}

// "bind-key [-r] [-N note] -T table key command..." -> (table, key, binding).
pub(super) fn parse_binding(line: &str) -> Option<(String, String, Binding)> {
    let line = line.trim();
    let rest = line.strip_prefix("bind-key")?;
    // Walk words by hand: the command keeps its own quoting.
    let mut s = rest.trim_start();
    let mut table = "prefix".to_string();
    let mut repeat = false;
    loop {
        let (word, after) = next_word(s)?;
        match word.as_str() {
            "-r" | "-n" => {
                repeat |= word == "-r";
                if word == "-n" {
                    table = "root".into();
                }
                s = after;
            }
            "-N" => {
                let (_, after) = next_word(after)?;
                s = after;
            }
            "-T" => {
                let (t, after) = next_word(after)?;
                table = t;
                s = after;
            }
            _ => {
                return Some((table, word, Binding { command: after.trim().to_string(), repeat }));
            }
        }
    }
}

// One word (unquoted) and the rest after it.
pub(super) fn next_word(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let mut end = 0;
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    while end < bytes.len() {
        let b = bytes[end];
        match quote {
            Some(q) if b == q => quote = None,
            Some(b'"') if b == b'\\' => end += 1,
            Some(_) => {}
            None if b == b' ' || b == b'\t' => break,
            None if b == b'\'' || b == b'"' => quote = Some(b),
            None if b == b'\\' => end += 1,
            None => {}
        }
        end += 1;
    }
    let end = end.min(s.len());
    let word = tokens(&s[..end]).into_iter().next().unwrap_or_default();
    Some((word, &s[end..]))
}

/// A key press as a tmux key name, for keys that don't type a character
/// (or not one tmux would see as that key). `vk` is the virtual key.
pub(super) fn special_key(vk: u16, shift: bool, ctrl: bool, alt: bool) -> Option<String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let base = match VIRTUAL_KEY(vk) {
        VK_UP => "Up",
        VK_DOWN => "Down",
        VK_LEFT => "Left",
        VK_RIGHT => "Right",
        VK_HOME => "Home",
        VK_END => "End",
        VK_PRIOR => "PPage",
        VK_NEXT => "NPage",
        VK_INSERT => "IC",
        VK_DELETE => "DC",
        // Normal tmux receives BS (^H) for Ctrl+Backspace. C-BSpace
        // can be dropped entirely by send-keys -K.
        VK_BACK if ctrl && !alt => return Some("C-h".into()),
        VK_BACK => "BSpace",
        VK_TAB if shift && !ctrl && !alt => return Some("BTab".into()),
        VK_TAB if ctrl => "Tab",
        VK_RETURN if ctrl || shift => "Enter",
        v if (VK_F1.0..=VK_F12.0).contains(&v.0) => return Some(with_mods(&format!("F{}", v.0 - VK_F1.0 + 1), shift, ctrl, alt)),
        _ => return None,
    };
    Some(with_mods(base, shift, ctrl, alt))
}

/// Whether a key name (from special_key) is one of tmux's special keys
/// that send-keys -K loses in tmux 3.8: arrows, Home, End, PPage, NPage,
/// IC, DC, BTab, F1-F12, with any modifiers. (BSpace, Tab and Enter
/// arrive.)
pub(super) fn is_special_key(name: &str) -> bool {
    let mut base = name;
    while let Some(rest) = base.strip_prefix("C-").or_else(|| base.strip_prefix("M-")).or_else(|| base.strip_prefix("S-")) {
        base = rest;
    }
    matches!(base, "Up" | "Down" | "Left" | "Right" | "Home" | "End" | "PPage" | "NPage" | "IC" | "DC" | "BTab")
        || base.strip_prefix('F').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

pub(super) fn with_mods(base: &str, shift: bool, ctrl: bool, alt: bool) -> String {
    let mut s = String::new();
    if ctrl {
        s.push_str("C-");
    }
    if alt {
        s.push_str("M-");
    }
    if shift {
        s.push_str("S-");
    }
    s.push_str(base);
    s
}

/// A typed character (WM_CHAR) as a tmux key name; `alt` adds Meta.
pub(super) fn char_key(c: char, alt: bool) -> String {
    let base = match c {
        // Enter is CR; Ctrl+J comes as LF, which tmux calls C-j (a pane
        // binding for many: C-hjkl).
        '\r' => "Enter".to_string(),
        '\t' => "Tab".to_string(),
        '\x1b' => "Escape".to_string(),
        ' ' => "Space".to_string(),
        '\x7f' => "BSpace".to_string(),
        '\0' => "C-Space".to_string(),
        c if (c as u32) < 0x1b => format!("C-{}", (b'a' + c as u8 - 1) as char),
        '\x1c' => "C-\\".to_string(),
        '\x1d' => "C-]".to_string(),
        '\x1e' => "C-^".to_string(),
        '\x1f' => "C-_".to_string(),
        c => c.to_string(),
    };
    if alt { format!("M-{base}") } else { base }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_hooks_only_run_in_server_blocks_or_notifications() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.clip_token = Some("test".into());
        c.feed(b"%paste-buffer-changed other\n%begin 1 4 0\n%message svclip test write %0 my buffer\n%end 1 4 0\n");
        assert_eq!(c.take_out(), b"show-buffer -b 'my buffer'\n");
        // Simulate a failed read without touching the actual clipboard.
        c.feed(b"%begin 1 5 1\n%message svclip test write %0 unrelated\n%error 1 5 1\n");
        c.feed(b"%begin 1 6 0\n%message svclip wrong write %0 unrelated\n%end 1 6 0\n");
        assert!(c.take_out().is_empty());
        c.feed(b"%message svclip test write %0 \n");
        assert_eq!(c.take_out(), b"show-buffer -b 'other'\n");
    }

    #[test]
    fn upload_target_is_resolved_between_switches_and_dropped_on_reconnect() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2}\n".to_vec());
        c.reqs.clear();
        c.take_out();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let target = || {
            let seen = seen.clone();
            Box::new(move |id| seen.borrow_mut().push(id))
        };
        c.upload_target(target());
        assert!(c.take_out().is_empty());
        c.select(2);
        c.upload_target(target());
        c.feed(b"%begin 1 1 1\n%end 1 1 1\n");
        c.upload_target(target());
        assert_eq!(*seen.borrow(), [1]);
        c.feed(b"%begin 1 2 1\n%2\n%end 1 2 1\n%begin 1 3 1\n%2\n%end 1 3 1\n");
        assert_eq!(*seen.borrow(), [1, 2, 2]);
        c.select(2);
        c.upload_target(target());
        c.started();
        assert!(!c.reqs.iter().any(|req| matches!(req, Req::UploadTarget(_))));
        assert_eq!(*seen.borrow(), [1, 2, 2]);
    }

    #[test]
    fn upload_paste_keeps_original_target_and_cleans_up_on_error() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.paste_uploaded(17, "/tmp/test ");
        let commands = String::from_utf8(c.take_out()).unwrap();
        let name = commands.split_whitespace().nth(2).unwrap();
        assert!(commands.ends_with(&format!("paste-buffer -p -d -b {name} -t %17 ; display -p done\n")));
        c.feed(b"%begin 1 1 1\n%end 1 1 1\n%begin 1 2 1\ncan't find pane: %17\n%error 1 2 1\n");
        assert_eq!(c.take_out(), format!("delete-buffer -b {name}\n").as_bytes());
        assert!(c.message.as_ref().unwrap().contains("%17"));
    }

    #[test]
    fn synchronized_paste_replies_end_before_the_next_request() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.paste("line");
        c.refresh_status();
        // set-buffer, run -C, three paste-buffer commands and delete-buffer.
        for n in 1..=6 {
            c.feed(format!("%begin 1 {n} 1\n%end 1 {n} 1\n").as_bytes());
        }
        c.feed(b"%begin 1 7 1\ndone\n%end 1 7 1\n%begin 1 8 1\n$0/0=@0 |updated\n%end 1 8 1\n");
        assert_eq!(c.status, "updated");
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn failed_buffer_does_not_consume_the_next_reply() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.paste("text");
        c.send("display-message", Req::User);
        c.feed(b"%begin 1 1 1\nbuffer failed\n%error 1 1 1\n%begin 1 2 1\nnext error\n%error 1 2 1\n");
        assert_eq!(c.message.as_deref(), Some("next error"));
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn concurrent_pastes_use_separate_buffers() {
        let paste = || {
            let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
            let prefix = "x".repeat(4095);
            c.paste(&format!("{prefix}🌍\r\nnext"));
            let commands = String::from_utf8(c.take_out()).unwrap();
            let name = commands.split_whitespace().nth(2).unwrap();
            assert!(commands.starts_with(&format!("set-buffer -b {name} -- \"{prefix}🌍\\nnext\" ; run -C ")));
            assert!(commands.ends_with(&format!("delete-buffer -b {name} ; display -p done'\n")));
            name.to_string()
        };
        assert_ne!(paste(), paste());
    }

    #[test]
    fn typed_keys() {
        assert_eq!(char_key('\r', false), "Enter");
        assert_eq!(char_key('\n', false), "C-j");
        assert_eq!(char_key('\x08', false), "C-h");
        assert_eq!(char_key('\x0b', false), "C-k");
        assert_eq!(char_key('\x0c', false), "C-l");
        assert_eq!(char_key('\t', false), "Tab");
        assert_eq!(char_key('a', true), "M-a");
    }

    #[test]
    fn bindings() {
        let binding = |cmd: &str| Binding { command: cmd.into(), repeat: false };
        assert_eq!(parse_binding("bind-key    -T root         M-.                    command-prompt"), Some(("root".into(), "M-.".into(), binding("command-prompt"))));
        assert_eq!(
            parse_binding("bind-key    -T prefix       ,                      command-prompt -I \"#W\" { rename-window -- \"%%\" }"),
            Some(("prefix".into(), ",".into(), binding("command-prompt -I \"#W\" { rename-window -- \"%%\" }")))
        );
        assert_eq!(parse_binding("bind-key    -T prefix       \\;                     last-pane"), Some(("prefix".into(), ";".into(), binding("last-pane"))));
        assert_eq!(parse_binding("bind-key    -T prefix       '\"'                    split-window"), Some(("prefix".into(), "\"".into(), binding("split-window"))));
        let up = Binding { command: "select-pane -U".into(), repeat: true };
        assert_eq!(parse_binding("bind-key -r -T prefix       Up                     select-pane -U"), Some(("prefix".into(), "Up".into(), up)));
    }

    #[test]
    fn repeat_replies_keep_the_next_command_aligned() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.styles.prefix = "C-b".into();
        c.reply(Req::Keys, false, b"bind-key -r -T prefix Up select-pane -U\n".to_vec());
        c.key_name("C-b");
        c.key_name("Up");
        c.key_name("Up");
        c.refresh_status();
        for n in 1..=4 {
            c.feed(format!("%begin 1 {n} 1\n%end 1 {n} 1\n").as_bytes());
        }
        c.feed(b"%begin 1 5 1\nupdated\n%end 1 5 1\n");
        assert_eq!(c.status, "updated");
        assert!(c.reqs.is_empty());
    }

    #[test]
    fn reconnect_clears_prefix_and_repeat() {
        let mut c = Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}));
        c.styles.prefix = "C-b".into();
        c.reply(Req::Keys, false, b"bind-key -r -T prefix Up select-pane -U\n".to_vec());
        for repeat in [false, true] {
            c.key_name("C-b");
            if repeat {
                c.key_name("Up");
                assert!(c.repeating.is_some());
            }
            c.started();
            c.take_out();
            c.key_name("Up");
            assert_eq!(c.take_out(), b"send-keys 'Up'\n");
        }
    }

    #[test]
    fn special_keys() {
        for k in ["PPage", "NPage", "Up", "C-Left", "M-S-Home", "DC", "IC", "BTab", "F5", "C-F12"] {
            assert!(is_special_key(k), "{k}");
        }
        for k in ["a", "C-f", "Enter", "S-Enter", "BSpace", "Tab", "C-Tab", "F", "Fx", "M-."] {
            assert!(!is_special_key(k), "{k}");
        }
    }

    #[test]
    fn words() {
        assert_eq!(tokens("-I \"#W\" { rename-window -- \"%%\" }"), vec!["-I", "#W", "rename-window -- \"%%\""]);
        assert_eq!(tokens("-p \"kill-pane #P? (y/n)\" kill-pane"), vec!["-p", "kill-pane #P? (y/n)", "kill-pane"]);
    }

    #[test]
    fn keys() {
        assert_eq!(char_key('\x08', false), "C-h");
        assert_eq!(char_key('\r', true), "M-Enter");
        assert_eq!(char_key('.', true), "M-.");
        assert_eq!(char_key('å', false), "å");
        assert_eq!(with_mods("Enter", false, true, false), "C-Enter");
    }
}
