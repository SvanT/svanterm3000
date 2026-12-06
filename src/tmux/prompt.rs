// command-prompt and confirm-before: tmux would wait for typing in a
// prompt a control client can't show, so the app has a minimal one in
// the status line (or, with -P, over a pane's last row).
use crate::panes::Panes;
use super::proto::quote;
use super::{Client, CopyPrompt, Prompt, PromptKind, Req};
use super::keys::tokens;

impl Client {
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
        if input.contains('#') {
            self.send(&format!("display-message -p {}", quote(&input)), Req::PromptInput);
        }
        self.prompt = Some(Prompt { label, input, kind, pane: None });
        self.rebuild_decor();
    }

    pub(super) fn prompt_key(&mut self, name: &str) {
        let Some(p) = self.prompt.as_mut() else { return };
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
        let search = match &p.kind {
            PromptKind::Command { copy: Some(CopyPrompt { pane, search: Some(down), .. }), .. } => Some((*pane, *down)),
            _ => None,
        };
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
            "Escape" | "C-c" | "C-g" => {
                self.prompt = None;
                if let Some((pane, down)) = search {
                    self.with_copy(pane, |m, g| m.search_preview(g, down, None));
                    self.copy_changed(pane);
                }
            }
            "BSpace" | "C-h" => {
                p.input.pop();
            }
            "C-u" => p.input.clear(),
            "Space" => p.input.push(' '),
            n if n.chars().count() == 1 => p.input.push_str(n),
            _ => {}
        }
        // A search shows where it would go as it's typed.
        if let (Some((pane, down)), Some(p)) = (search, self.prompt.as_ref()) {
            let text = p.input.clone();
            self.with_copy(pane, |m, g| m.search_preview(g, down, Some(&text)));
            self.copy_changed(pane);
        }
        self.rebuild_decor();
    }

    // A prompt's command with its input put in: from copy mode, its words
    // are filled in one by one (no quoting needed) and run there.
    pub(super) fn run_template(&mut self, template: &str, input: &str, copy: Option<u32>) {
        let fill = |s: &str| s.replace("%%%", input).replace("%%", input).replace("%1", input);
        if copy.is_some() {
            let words: Vec<String> = tokens(template).iter().map(|w| fill(w)).collect();
            for c in words.split(|w| w == ";") {
                if !c.is_empty() {
                    self.run_command(c, copy);
                }
            }
        } else {
            let line = fill(template);
            if !line.trim().is_empty() {
                self.send(&line, Req::User);
            }
        }
    }
}
