// command-prompt and confirm-before: tmux would wait for typing in a
// prompt a control client can't show, so the app has a minimal one in
// the status line (or, with -P, over a pane's last row).
use crate::panes::Panes;
use super::proto::quote;
use super::{Client, CopyPrompt, Prompt, PromptKind, Req};
use super::keys::{join_words, tokens};
use super::style::{self, Cell, Style};

pub(super) enum Input {
    Key(String),
    Paste(String),
    Upload(Box<dyn FnOnce(u32)>),
}

impl Prompt {
    pub(super) fn search(&self) -> Option<(u32, bool)> {
        let PromptKind::Command { copy: Some(cp), .. } = &self.kind else { return None };
        Some((cp.pane, cp.search?))
    }

    fn insert(&mut self, text: &str) {
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn edit(&mut self, name: &str) {
        let at = self.cursor;
        let prev = || self.input[..at].char_indices().next_back().map_or(0, |(i, _)| i);
        let next = || at + self.input[at..].chars().next().map_or(0, char::len_utf8);
        match name {
            "Left" | "C-b" => self.cursor = prev(),
            "Right" | "C-f" => self.cursor = next(),
            "Home" | "C-a" => self.cursor = 0,
            "End" | "C-e" => self.cursor = self.input.len(),
            "BSpace" | "C-h" => {
                self.cursor = prev();
                self.input.drain(self.cursor..at);
            }
            "DC" | "C-d" => { self.input.drain(at..next()); }
            "C-k" => self.input.truncate(at),
            "C-u" => {
                self.input.clear();
                self.cursor = 0;
            }
            "Space" => self.insert(" "),
            n if n.chars().count() == 1 => self.insert(n),
            _ => {}
        }
    }

    // Keep the label fixed and scroll the input far enough to show the cursor.
    pub(super) fn line(&self, width: usize, style: Style) -> (Vec<Option<Cell>>, usize) {
        let label: usize = self.label.chars().map(style::char_width).sum();
        let mut x = label;
        let mut start = self.cursor;
        for (i, c) in self.input[..self.cursor].char_indices().rev() {
            let w = style::char_width(c);
            if x + w >= width { break; }
            start = i;
            x += w;
        }
        let end = self.input[self.cursor..].char_indices().nth(width.saturating_sub(x))
            .map_or(self.input.len(), |(i, _)| self.cursor + i);
        let text = format!("{}{}", self.label, &self.input[start..end]).replace('#', "##");
        (style::draw(&text, style, width), x.min(width.saturating_sub(1)))
    }
}

impl Client {
    pub(super) fn cancel_prompt(&mut self) {
        let Some(p) = self.prompt.take() else { return };
        // Keep the reply queue aligned, but don't apply an old #W or #P
        // expansion to a new prompt.
        for req in &mut self.reqs {
            if matches!(req, Req::PromptLabel | Req::PromptInput) {
                *req = Req::Ignore;
            }
        }
        if let Some((pane, down)) = p.search() {
            self.with_copy(pane, |m, g| m.search_preview(g, down, None));
            self.copy_changed(pane);
        }
        self.rebuild_decor();
    }

    // command-prompt's arguments; from copy mode (`copy`: its pane), the
    // commands it runs run there.
    pub(super) fn open_command_prompt(&mut self, words: &[String], copy: Option<u32>) {
        let (mut label, mut input, mut template) = (None, None, None);
        let mut flags = String::new();
        let mut i = 0;
        while i < words.len() {
            match words[i].as_str() {
                "-I" => {
                    input = words.get(i + 1).cloned();
                    i += 1;
                }
                "-p" => {
                    label = words.get(i + 1).cloned();
                    i += 1;
                }
                "-t" | "-T" => i += 1,
                w if w.starts_with('-') && w.len() > 1 && template.is_none() => flags.push_str(&w[1..]),
                w => template = Some(w.to_string()),
            }
            i += 1;
        }
        let copy = copy.map(|pane| {
            let t = template.as_deref().unwrap_or("");
            let search = if t.contains("search-forward") {
                Some(true)
            } else if t.contains("search-backward") {
                Some(false)
            } else {
                None
            };
            CopyPrompt { pane, numeric: flags.contains('N'), single: flags.contains('1'), search }
        });
        let first = |s: String| s.split(',').next().unwrap_or("").to_string();
        let label = label.map(first).unwrap_or_else(|| match &template {
            Some(t) => format!("({}) ", t.split_whitespace().next().unwrap_or("")),
            None => ":".into(),
        });
        let input = input.map(first).unwrap_or_default();
        let pane = flags.contains('P').then(|| copy.map(|c| c.pane).or(self.active_pane())).flatten();
        self.open_prompt(label, input, PromptKind::Command { template, copy });
        if let Some(p) = self.prompt.as_mut() {
            p.pane = pane;
            self.rebuild_decor();
        }
    }

    pub(super) fn open_confirm(&mut self, args: &str) {
        let words = tokens(args);
        let (mut label, mut key, mut command) = (None, "y".to_string(), None);
        let mut i = 0;
        while i < words.len() {
            match words[i].as_str() {
                "-p" => {
                    label = words.get(i + 1).cloned();
                    i += 1;
                }
                "-c" => {
                    key = words.get(i + 1).cloned().unwrap_or(key);
                    i += 1;
                }
                "-t" => i += 1,
                w if w.starts_with('-') && w.len() > 1 && command.is_none() => {}
                w => command = Some(w.to_string()),
            }
            i += 1;
        }
        let Some(command) = command else { return };
        let label = label.unwrap_or_else(|| format!("Confirm '{command}'? ({key}/n) "));
        self.open_prompt(label, String::new(), PromptKind::Confirm { command, key });
    }

    pub(super) fn open_prompt(&mut self, label: String, input: String, kind: PromptKind) {
        // Formats in them (#W, #P) are expanded by tmux.
        if label.contains('#') {
            self.send(&format!("display-message -p {}", quote(&label)), Req::PromptLabel);
        }
        let pending = input.contains('#').then(Vec::new);
        if pending.is_some() {
            self.send(&format!("display-message -p {}", quote(&input)), Req::PromptInput);
        }
        self.prompt = Some(Prompt { label, cursor: input.len(), input, pending, kind, pane: None });
        self.rebuild_decor();
    }

    // A rename can be edited or submitted before tmux expands #W.
    pub(super) fn prompt_initial(&mut self, input: String) {
        let Some(p) = self.prompt.as_mut() else { return };
        let Some(events) = p.pending.take() else { return };
        p.cursor = input.len();
        p.input = input;
        self.rebuild_decor();
        self.replay_input(events);
    }

    pub(super) fn replay_input(&mut self, events: Vec<Input>) {
        for event in events {
            match event {
                Input::Key(k) => self.key_name(&k),
                Input::Paste(text) => self.paste(&text),
                Input::Upload(start) => self.upload_target(start),
            }
        }
    }

    pub(super) fn prompt_paste(&mut self, text: &str) {
        let Some(p) = self.prompt.as_mut() else { return };
        if let Some(queue) = &mut p.pending {
            queue.push(Input::Paste(text.into()));
            return;
        }
        // A paste cannot confirm a command or submit a second line.
        let PromptKind::Command { copy, .. } = &p.kind else { return };
        if copy.is_some_and(|c| c.single || c.numeric) { return; }
        p.insert(text.split(char::is_control).next().unwrap_or_default());
        self.prompt_changed();
    }

    pub(super) fn prompt_key(&mut self, name: &str) {
        let Some(p) = self.prompt.as_mut() else { return };
        if let Some(queue) = &mut p.pending {
            queue.push(Input::Key(name.into()));
            return;
        }
        if let PromptKind::Command { copy: Some(cp), template } = &p.kind {
            let (cp, template) = (*cp, template.clone().unwrap_or_default());
            // -1: the next key is the answer.
            if cp.single {
                self.prompt = None;
                let ch = match name {
                    "Space" => Some(" ".to_string()),
                    n if n.chars().count() == 1 => Some(n.to_string()),
                    _ => None,
                };
                if let Some(ch) = ch.filter(|_| !matches!(name, "Escape" | "C-c" | "C-g")) {
                    self.run_template(&template, &ch, Some(cp.pane));
                }
                self.rebuild_decor();
                return;
            }
            // -N: digits; any other key ends it (the count is set) and then
            // goes on as a key.
            if cp.numeric && !(name.len() == 1 && name.as_bytes()[0].is_ascii_digit()) {
                let input = self.prompt.take().map(|p| p.input).unwrap_or_default();
                self.run_template(&template, &input, Some(cp.pane));
                self.rebuild_decor();
                self.key_name(name);
                return;
            }
        }
        if let PromptKind::Confirm { command, key } = &p.kind {
            let yes = name == key;
            let command = command.clone();
            self.prompt = None;
            if yes {
                self.send(&command, Req::User);
            }
            self.rebuild_decor();
            return;
        }
        let search = p.search();
        match name {
            "Enter" => {
                let p = self.prompt.take().unwrap();
                if let PromptKind::Command { template, copy } = p.kind {
                    if let Some((pane, _)) = search {
                        self.with_copy(pane, |m, _| m.end_preview());
                    }
                    match template {
                        Some(t) => self.run_template(&t, &p.input, copy.map(|c| c.pane)),
                        None if !p.input.trim().is_empty() => self.send(&p.input, Req::User),
                        None => {}
                    }
                }
                if let Some((pane, _)) = search {
                    self.copy_changed(pane);
                }
            }
            "Escape" | "C-c" | "C-g" => return self.cancel_prompt(),
            _ => p.edit(name),
        }
        self.prompt_changed();
    }

    fn prompt_changed(&mut self) {
        // A search shows where it would go as it's typed.
        if let Some(p) = &self.prompt && let Some((pane, down)) = p.search() {
            let text = p.input.clone();
            self.with_copy(pane, |m, g| m.search_preview(g, down, Some(&text)));
            self.copy_changed(pane);
        }
        self.rebuild_decor();
    }

    // Substitute into parsed arguments once. Quotes, dollars, semicolons
    // and percent signs typed into a rename are data.
    pub(super) fn run_template(&mut self, template: &str, input: &str, copy: Option<u32>) {
        for command in tokens(template).split(|s| s == ";").filter(|c| !c.is_empty()) {
            let words: Vec<_> = command.iter().map(|word| fill(word, input)).collect();
            if copy.is_some() {
                self.run_command(&words, copy);
            } else {
                self.send(&join_words(&words), Req::User);
            }
        }
    }
}

fn fill(mut word: &str, input: &str) -> String {
    let mut out = String::new();
    while let Some((before, after)) = word.split_once('%') {
        out.push_str(before);
        if let Some(tail) = after.strip_prefix("%%").or_else(|| after.strip_prefix(['%', '1'])) {
            out.push_str(input);
            word = tail;
        } else {
            out.push('%');
            word = after;
        }
    }
    out + word
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Client {
        Client::new(0, 80, 24, (8, 16), std::rc::Rc::new(|_| {}))
    }

    #[test]
    fn local_prompt_waits_for_the_pane_change_and_keeps_following_input() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2}\n".to_vec());
        c.reqs.clear();
        c.take_out();
        c.reply(Req::Keys, false, b"bind-key -T root r command-prompt\n".to_vec());
        c.select(2);
        c.key_name("r");
        c.text("pre", false);
        c.paste("fix");
        c.key_name("!");
        c.feed(b"%begin 1 1 1\n%end 1 1 1\n");
        assert!(c.prompt.is_none());
        c.feed(b"%window-pane-changed @0 %2\n%begin 1 2 1\n%2\n%end 1 2 1\n");
        assert_eq!(c.active_pane(), Some(2));
        assert_eq!(c.prompt.as_ref().unwrap().input, "prefix!");
        c.cancel_prompt();
        c.select(1);
        c.key_name("r");
        c.paste("stale");
        c.started();
        assert!(c.after_switch.is_empty());
    }

    #[test]
    fn early_edits_and_paste_follow_the_expanded_window_name() {
        let mut c = client();
        c.open_command_prompt(&tokens("-I '#W' { rename-window \"%%\" }"), None);
        c.take_out();
        c.key_name("Left");
        c.paste("字 %1");
        c.text("!\r", false);
        assert!(c.take_out().is_empty());
        c.reply(Req::PromptInput, false, "漢🌍\n".as_bytes().to_vec());
        assert_eq!(c.take_out(), "'rename-window' '漢字 %1!🌍'\n".as_bytes());
        assert!(c.prompt.is_none());
    }

    #[test]
    fn late_format_replies_cannot_replace_a_new_prompt() {
        let mut c = client();
        c.feed(b"%session-changed $0 cc\n%session-window-changed $0 @1\n");
        c.feed(b"%begin 1 1 1\n%end 1 1 1\n"); // status
        let rename = tokens("-p '#P' -I '#W' { rename-window \"%%\" }");
        c.open_command_prompt(&rename, None);
        c.text("lost\r", false);
        c.feed(b"%session-window-changed $0 @2\n");
        assert!(c.prompt.is_none());
        c.open_command_prompt(&rename, None);
        c.text("new", false);
        for value in ["old label", "old input", "status", "label", "window"] {
            c.feed(format!("%begin 1 1 1\n{value}\n%end 1 1 1\n").as_bytes());
        }
        let p = c.prompt.unwrap();
        assert_eq!(p.label, "label");
        assert_eq!(p.input, "windownew");
    }

    #[test]
    fn switching_panes_restores_search_preview() {
        let mut c = client();
        c.reply(Req::Windows, false, b"@0 1 %1 abcd,21x6,0,0{10x6,0,0,1,10x6,11,0,2}\n".to_vec());
        c.panes.get_mut(&1).unwrap().term.write(b"needle\r\n");
        c.enter_copy(1, "");
        let cursor = c.panes[&1].copy_cursor();
        let search = tokens("-P { send-keys -X search-backward -- \"%%\" }");
        c.open_command_prompt(&search, Some(1));
        c.paste("needle");
        assert_ne!(c.panes[&1].copy_cursor(), cursor);
        c.feed(b"%window-pane-changed @1 %3\n%window-pane-changed @0 %1\n");
        assert!(c.prompt.is_some());
        c.feed(b"%window-pane-changed @0 %2\n");
        assert!(c.prompt.is_none() && c.prompt_cursor.is_none());
        assert_eq!(c.panes[&1].copy_cursor(), cursor);
        c.feed(b"%window-pane-changed @0 %1\n");
        c.open_command_prompt(&search, Some(1));
        c.exit_copy(1);
        assert!(c.prompt.is_none() && c.prompt_cursor.is_none());
    }

    #[test]
    fn paste_cannot_submit_or_confirm() {
        let mut c = client();
        c.open_command_prompt(&[], None);
        c.paste("rename-window new\r\nkill-window");
        assert_eq!(c.prompt.as_ref().unwrap().input, "rename-window new");
        c.key_name("Escape");
        c.open_confirm("kill-window");
        c.paste("y");
        assert!(c.prompt.is_some());
        c.key_name("n");
        assert!(c.take_out().is_empty());
    }

    #[test]
    fn prompt_arguments_are_literal_and_substituted_once() {
        let mut c = client();
        let input = "it's \"$HOME\" ; %1 %%";
        c.run_template("rename-window \"%%%\"", input, None);
        assert_eq!(c.take_out(), format!("'rename-window' {}\n", quote(input)).as_bytes());
        assert_eq!(fill("x%%:%1/%2", "%1"), "x%1:%1/%2");
        c.run_template("unbind -n %%", "F4", None);
        assert_eq!(c.take_out(), b"'unbind' '-n' 'F4'\nlist-keys\n");
    }

    #[test]
    fn prompt_scroll_and_edit_use_character_boundaries() {
        let mut c = client();
        c.open_command_prompt(&[], None);
        c.paste("ab漢字!");
        c.key_name("Left");
        let p = c.prompt.as_ref().unwrap();
        let (line, x) = p.line(6, Style::default());
        assert_eq!(x, 5);
        assert_eq!(line.iter().filter_map(|cell| cell.as_ref()?.ch).collect::<String>(), ":漢字!");
        c.key_name("BSpace");
        c.key_name("Left");
        c.key_name("DC");
        assert_eq!(c.prompt.as_ref().unwrap().input, "ab!");
    }
}
