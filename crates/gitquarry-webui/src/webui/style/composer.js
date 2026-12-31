// Write/Preview tabs, side-by-side and full-screen views, a markdown toolbar,
// keyboard shortcuts and list continuation over a textarea, progressive
// enhancement only: without this file the textarea is a plain field that
// submits as before. Unsent text is kept as a draft in `localStorage`;
// `app.js`, which every page has, decides which drafts are still honoured and
// drops the rest (`window.gqDrafts`).
//
// Reads what `repo::composer` renders: `textarea[data-composer]` carrying
// `data-preview-url` and `data-repo`, and the localized names as JSON in this
// script tag's `data-labels`; the CSRF token is the one the surrounding form
// already has. The preview is the server's own sanitized rendering (`POST
// /_markdown/preview`), so it is inserted as HTML; nothing is rendered here.
// `#` and `@` completion reads `data-issues-suggest-url` and
// `data-users-suggest-url`; suggestions are only ever set as text content.
(function () {
  "use strict";

  // `currentScript` is only set while the script first runs.
  const LABELS = JSON.parse((document.currentScript && document.currentScript.dataset.labels) || "{}");
  const mac = /Mac|iP(ad|hone|od)/.test(navigator.platform);

  // `key` is a `KeyboardEvent.code`, so a shortcut stays on the same physical
  // key whatever the layout prints there; `hint` is what the tooltip shows.
  const TOOLS = [
    { id: "h1", heading: 1, icon: "M2 3v10M7.5 3v10M2 8h5.5M10.5 8.5l2-1.5v6" },
    { id: "h2", heading: 2, icon: "M2 3v10M7.5 3v10M2 8h5.5M10 8.5c.3-2 3.8-2 3.8 0 0 1.5-3.8 3-3.8 4.5h4" },
    { id: "h3", heading: 3, icon: "M2 3v10M7.5 3v10M2 8h5.5M10 7h3.8l-2 2.5c3 0 2.8 3.5.3 3.5-1 0-1.7-.4-2.1-1" },
    { id: "bold", before: "**", after: "**", icon: "M4.5 3H9a2.5 2.5 0 0 1 0 5H4.5zM4.5 8h5a2.5 2.5 0 0 1 0 5h-5z", key: "KeyB", hint: "B" },
    { id: "italic", before: "_", after: "_", icon: "M7 3h5M4 13h5M9.5 3l-3 10", key: "KeyI", hint: "I" },
    { id: "strike", before: "~~", after: "~~", icon: "M2 8h12M11 4.5C10.5 3.5 9.4 3 8 3 6.2 3 5 3.9 5 5.2M5 11.3c.5 1.1 1.7 1.7 3.1 1.7 1.8 0 3-.9 3-2.3" },
    { id: "code", before: "`", after: "`", icon: "M5 4 1.5 8 5 12M11 4l3.5 4-3.5 4", key: "KeyE", hint: "E" },
    { id: "link", before: "[", after: "](https://)", icon: "M6.5 9.5l3-3M7.5 4.5 9 3a2.8 2.8 0 0 1 4 4l-1.5 1.5M8.5 11.5 7 13a2.8 2.8 0 0 1-4-4l1.5-1.5", key: "KeyK", hint: "K" },
    { id: "image", before: "![", after: "](https://)", icon: "M2 3h12v10H2zM2.5 12 6 8.5l3 3 2-2 3 3M10.5 6h.01" },
    { id: "list", prefix: "- ", icon: "M6 4h8M6 8h8M6 12h8M2.5 4h.01M2.5 8h.01M2.5 12h.01", key: "Digit8", shift: true, hint: "8" },
    { id: "numbered", numbered: true, icon: "M7 4h7M7 8h7M7 12h7M2 3l1.2-.8V6M2 10c.3-1 2.2-.9 2.2.2C4.2 11.1 2 12.3 2 13.2h2.4", key: "Digit7", shift: true, hint: "7" },
    { id: "task", prefix: "- [ ] ", icon: "M2 2.5h4.5V7H2zM2 9.5h4.5V14H2zM3 4.7l1 1 1.6-2M9 4.7h5M9 11.7h5" },
    { id: "quote", prefix: "> ", icon: "M2.5 4h4v4h-4zM6.5 8c0 2.2-1 3.5-3 4M9.5 4h4v4h-4zM13.5 8c0 2.2-1 3.5-3 4", key: "Digit9", shift: true, hint: "9" },
    { id: "codeblock", fence: true, icon: "M6 2.5c-3 0-.5 5.5-3.5 5.5C5.5 8 3 13.5 6 13.5M10 2.5c3 0 .5 5.5 3.5 5.5-3 0-.5 5.5-3.5 5.5" },
    { id: "table", table: true, icon: "M2 3h12v10H2zM2 6.5h12M2 10h12M8 6.5V13" },
    { id: "details", details: true, icon: "M2 2.5 6.5 5 2 7.5zM9 5h5M6 9.5h8M6 13h8" },
  ];

  // What highlight.js calls them; the first is a block with no language.
  const LANGUAGES = ["", "bash", "c", "cpp", "css", "diff", "go", "html", "java", "javascript", "json",
    "python", "rust", "sql", "toml", "typescript", "yaml"];

  const SVG = "http://www.w3.org/2000/svg";

  // Decoration only: the button around it carries the name.
  function icon(path) {
    const node = document.createElementNS(SVG, "svg");
    const attrs = { viewBox: "0 0 16 16", class: "icon", fill: "none", stroke: "currentColor", "stroke-width": "1.4",
      "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true", focusable: "false" };
    Object.keys(attrs).forEach(function (key) { node.setAttribute(key, attrs[key]); });
    const shape = document.createElementNS(SVG, "path");
    shape.setAttribute("d", path);
    node.append(shape);
    return node;
  }

  function el(tag, attrs, text) {
    const node = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (key) {
      node.setAttribute(key, attrs[key]);
    });
    if (text !== undefined) node.textContent = text;
    return node;
  }

  // Through `execCommand` because it is the only way to change a textarea that
  // leaves the browser's undo stack working; `setRangeText` empties it.
  function replace(area, from, to, text) {
    area.focus();
    area.setSelectionRange(from, to);
    if (from === to && text === "") return;
    if (!document.execCommand(text === "" ? "delete" : "insertText", false, text)) {
      area.setRangeText(text, from, to, "end");
      area.dispatchEvent(new Event("input", { bubbles: true }));
    }
  }

  // Extends the selection to whole lines, so a list or quote over several of
  // them stays one block.
  function lineRange(area) {
    const value = area.value;
    const start = area.selectionStart;
    let last = area.selectionEnd;
    // A selection ending right after a newline does not take in the next line.
    if (last > start && value[last - 1] === "\n") last -= 1;
    const from = start === 0 ? 0 : value.lastIndexOf("\n", start - 1) + 1;
    const found = value.indexOf("\n", last);
    const to = found === -1 ? value.length : found;
    return { from: from, to: to, lines: value.slice(from, to).split("\n") };
  }

  function prefixLines(area, change) {
    const range = lineRange(area);
    const text = range.lines.map(change).join("\n");
    replace(area, range.from, range.to, text);
    if (range.lines.length > 1) area.setSelectionRange(range.from, range.from + text.length);
  }

  // Puts `text` on lines of its own, with the blank lines Markdown needs around
  // a block, and selects `length` characters from `at` within it.
  function insertBlock(area, text, at, length) {
    const start = area.selectionStart;
    const end = area.selectionEnd;
    const before = area.value.slice(0, start);
    const after = area.value.slice(end);
    const lead = before === "" || before.endsWith("\n\n") ? "" : before.endsWith("\n") ? "\n" : "\n\n";
    const tail = after.startsWith("\n\n") ? "" : after.startsWith("\n") ? "\n" : "\n\n";
    replace(area, start, end, lead + text + tail);
    const from = start + lead.length + at;
    area.setSelectionRange(from, from + length);
  }

  function applyTool(area, tool, label, language) {
    const chosen = area.value.slice(area.selectionStart, area.selectionEnd);
    if (tool.heading) {
      const mark = "#".repeat(tool.heading) + " ";
      // The same level again takes the heading off.
      prefixLines(area, function (line) {
        const bare = line.replace(/^#{1,6}\s+/, "");
        return line.startsWith(mark) ? bare : mark + bare;
      });
    } else if (tool.prefix) {
      prefixLines(area, function (line) { return tool.prefix + line; });
    } else if (tool.numbered) {
      prefixLines(area, function (line, i) { return i + 1 + ". " + line; });
    } else if (tool.fence) {
      const body = chosen || label("sample-code");
      // A fence inside the selection would close the block early.
      const fence = chosen.includes("```") ? "~~~~" : "```";
      const open = fence + language + "\n";
      insertBlock(area, open + body + "\n" + fence, open.length, body.length);
    } else if (tool.table) {
      const head = label("sample-column");
      const text = "| " + head + " 1 | " + head + " 2 |\n| --- | --- |\n|  |  |";
      insertBlock(area, text, 2, head.length + 2);
    } else if (tool.details) {
      const summary = label("sample-summary");
      const open = "<details>\n<summary>";
      // The blank lines make the inside Markdown again rather than raw HTML.
      const text = open + summary + "</summary>\n\n" + (chosen || label("sample-details")) + "\n\n</details>";
      insertBlock(area, text, open.length, summary.length);
    } else {
      const start = area.selectionStart;
      const inner = chosen || label("sample-text");
      replace(area, start, area.selectionEnd, tool.before + inner + tool.after);
      area.setSelectionRange(start + tool.before.length, start + tool.before.length + inner.length);
    }
  }

  // Quote markers, then a bullet or number with its optional task box.
  const LIST_ITEM = /^(\s*(?:>[ \t]?)*)(?:([-*+]|\d{1,9}[.)])([ \t]+)(\[[ xX]\][ \t]+)?)?/;

  function insideFence(text) {
    let fence = null;
    text.split("\n").forEach(function (line) {
      const match = /^[ \t>]*(`{3,}|~{3,})/.exec(line);
      if (!match) return;
      if (fence === null) fence = match[1];
      else if (match[1].startsWith(fence)) fence = null;
    });
    return fence !== null;
  }

  // Enter inside a list or quote starts the next item; on an empty item it
  // removes the marker, which ends the list.
  function continueList(area) {
    const caret = area.selectionStart;
    if (caret === 0 || caret !== area.selectionEnd) return false;
    const value = area.value;
    const from = value.lastIndexOf("\n", caret - 1) + 1;
    const match = LIST_ITEM.exec(value.slice(from, caret));
    if ((!match[2] && !match[1].includes(">")) || insideFence(value.slice(0, from))) return false;
    const found = value.indexOf("\n", caret);
    const rest = value.slice(caret, found === -1 ? value.length : found);
    if (caret - from === match[0].length && rest.trim() === "") {
      replace(area, from, caret, "");
      return true;
    }
    let next = match[1];
    if (match[2]) {
      const number = parseInt(match[2], 10);
      next += (Number.isNaN(number) ? match[2] : number + 1 + match[2].slice(-1)) + match[3];
      if (match[4]) next += "[ ] ";
    }
    replace(area, caret, caret, "\n" + next);
    return true;
  }

  function shortcut(event) {
    const primary = mac ? event.metaKey : event.ctrlKey;
    // AltGr arrives as Ctrl+Alt and types characters on many layouts.
    if (!primary || event.altKey) return undefined;
    return TOOLS.find(function (tool) {
      return tool.key === event.code && Boolean(tool.shift) === event.shiftKey;
    });
  }

  function hint(tool) {
    if (!tool.hint) return "";
    const keys = [mac ? "\u2318" : "Ctrl"];
    if (tool.shift) keys.push("Shift");
    keys.push(tool.hint);
    return " (" + keys.join("+") + ")";
  }

  // One Tab stop for the whole toolbar, arrows inside it, as the ARIA toolbar
  // pattern expects.
  function roving(toolbar) {
    const items = Array.from(toolbar.children);
    items.forEach(function (item, i) { item.tabIndex = i === 0 ? 0 : -1; });
    toolbar.addEventListener("keydown", function (event) {
      const at = items.indexOf(event.target);
      // Up and Down stay with the language list.
      const steps = { ArrowRight: at + 1, ArrowLeft: at - 1, Home: 0, End: items.length - 1 };
      if (at < 0 || !(event.key in steps)) return;
      event.preventDefault();
      const next = items[(steps[event.key] + items.length) % items.length];
      items[at].tabIndex = -1;
      next.tabIndex = 0;
      next.focus();
    });
  }

  // Long enough that typing does not send a request per word.
  const LIVE_PREVIEW_DELAY_MS = 700;
  const DRAFT_DELAY_MS = 500;
  const SUGGEST_DELAY_MS = 150;
  // A trigger counts only at the start of a word, so `a@b.c` and `x#1` in the
  // middle of a token are left alone.
  const TRIGGER = /(^|\s)([#@])([^\s#@]{0,64})$/;

  function suggestions(area, id, label) {
    const list = el("ul", { class: "composer-suggest", role: "listbox", id: id + "-suggest",
      "aria-label": label("suggestions") });
    list.hidden = true;
    area.setAttribute("aria-autocomplete", "list");
    area.setAttribute("aria-controls", list.id);
    area.setAttribute("aria-expanded", "false");
    area.after(list);

    let items = [];
    let active = -1;
    let trigger = null;
    let timer = null;
    let request = null;

    function close() {
      if (timer) clearTimeout(timer);
      if (request) request.abort();
      items = [];
      active = -1;
      trigger = null;
      list.hidden = true;
      list.textContent = "";
      area.setAttribute("aria-expanded", "false");
      area.removeAttribute("aria-activedescendant");
    }

    function highlight(index) {
      active = index;
      Array.prototype.forEach.call(list.children, function (node, i) {
        node.setAttribute("aria-selected", String(i === index));
      });
      if (index >= 0) area.setAttribute("aria-activedescendant", list.children[index].id);
      else area.removeAttribute("aria-activedescendant");
    }

    function choose(index) {
      const item = items[index];
      if (!item || !trigger) return;
      const insert = trigger.mark + item.value + " ";
      replace(area, trigger.start, area.selectionStart, insert);
      // After the insertion, whose input event would offer the same item again.
      close();
    }

    function render(found) {
      list.textContent = "";
      items = found;
      found.forEach(function (item, i) {
        const option = el("li", { class: "composer-suggest-item", role: "option", id: id + "-suggest-" + i,
          "aria-selected": "false" });
        option.append(el("span", { class: "composer-suggest-key" }, trigger.mark + item.value));
        if (item.hint) option.append(el("span", { class: "composer-suggest-hint" }, item.hint));
        // mousedown, not click: click would arrive after the textarea blurred.
        option.addEventListener("mousedown", function (event) {
          event.preventDefault();
          choose(i);
        });
        list.append(option);
      });
      list.hidden = found.length === 0;
      area.setAttribute("aria-expanded", String(found.length > 0));
      highlight(found.length > 0 ? 0 : -1);
    }

    function fetchSuggestions(current) {
      const url = current.mark === "#" ? area.dataset.issuesSuggestUrl : area.dataset.usersSuggestUrl;
      if (!url) return;
      if (request) request.abort();
      request = new AbortController();
      const query = new URLSearchParams({ repo: area.dataset.repo || "", q: current.query });
      fetch(url + "?" + query.toString(), {
        credentials: "same-origin",
        headers: { Accept: "application/json" },
        signal: request.signal,
      })
        .then(function (response) {
          if (!response.ok) throw new Error(String(response.status));
          return response.json();
        })
        .then(function (rows) {
          if (trigger !== current) return;
          render(rows.map(function (row) {
            return current.mark === "#"
              ? { value: String(row.number), hint: row.title }
              : { value: row.username };
          }));
        })
        .catch(function (error) {
          if (error.name !== "AbortError") close();
        });
    }

    area.addEventListener("input", function () {
      const caret = area.selectionStart;
      const match = TRIGGER.exec(area.value.slice(0, caret));
      if (!match || caret !== area.selectionEnd) {
        close();
        return;
      }
      const current = { mark: match[2], query: match[3], start: caret - match[3].length - 1 };
      trigger = current;
      if (timer) clearTimeout(timer);
      timer = setTimeout(function () { fetchSuggestions(current); }, SUGGEST_DELAY_MS);
    });

    area.addEventListener("keydown", function (event) {
      if (list.hidden || items.length === 0) return;
      if (event.key === "ArrowDown") {
        highlight((active + 1) % items.length);
      } else if (event.key === "ArrowUp") {
        highlight((active - 1 + items.length) % items.length);
      } else if (event.key === "Enter" || event.key === "Tab") {
        choose(active);
      } else if (event.key === "Escape") {
        close();
      } else {
        return;
      }
      event.preventDefault();
    });

    area.addEventListener("blur", close);
  }

  // The server's rendering of the textarea into `pane`. A text already shown is
  // not asked for again.
  function previewer(area, pane, csrf, label) {
    let pending = null;
    let shown = null;
    return function () {
      const text = area.value;
      if (text === shown) return;
      if (pending) pending.abort();
      shown = text;
      if (text.trim() === "") {
        pane.textContent = label("empty");
        return;
      }
      // A refresh of the side-by-side view keeps the old rendering meanwhile.
      if (!pane.firstElementChild) pane.textContent = label("loading");
      pending = new AbortController();
      const body = new URLSearchParams({ repo: area.dataset.repo || "", body: text, csrf: csrf.value });
      fetch(area.dataset.previewUrl, {
        method: "POST",
        body: body,
        credentials: "same-origin",
        signal: pending.signal,
      })
        .then(function (response) {
          if (!response.ok) throw new Error(String(response.status));
          return response.text();
        })
        .then(function (html) {
          pane.innerHTML = html;
        })
        .catch(function (error) {
          if (error.name === "AbortError") return;
          shown = null;
          pane.textContent = label("failed");
        });
    };
  }

  // Makes everything outside `root` unreachable by Tab, pointer and screen
  // reader, and returns what undoes it.
  function isolate(root) {
    const hidden = [];
    for (let node = root; node !== document.body; node = node.parentElement) {
      Array.from(node.parentElement.children).forEach(function (sibling) {
        if (sibling === node || sibling.inert) return;
        sibling.inert = true;
        hidden.push(sibling);
      });
    }
    return function () {
      hidden.forEach(function (node) { node.inert = false; });
    };
  }

  // `null` removes it. `false` if the browser refused.
  function writeDraft(key, draft) {
    try {
      if (draft) localStorage.setItem(key, JSON.stringify(draft));
      else localStorage.removeItem(key);
      return true;
    } catch (error) {
      console.warn("composer: draft not written", error);
      return false;
    }
  }

  // Tells whether the server's text is still the one a draft was written on,
  // without leaving a copy of that text in the browser. FNV-1a, plus the length.
  function hashText(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i += 1) hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193);
    return text.length + "-" + (hash >>> 0).toString(16);
  }

  // One per account, form and box, so that nobody is offered another's text.
  // From the form rather than the page's address: a refused submit may show the
  // form again at the address it was sent to, and that is still the same draft.
  function draftKey(area, action) {
    // A comment on a diff line is told apart from the next by its anchor.
    const fields = ["number", "anchor_path", "anchor_side", "anchor_line"].map(function (name) {
      const field = area.form.elements.namedItem(name);
      return field ? field.value : "";
    });
    return window.gqDrafts.prefix + [window.gqDrafts.account || "", area.dataset.repo, action, area.id]
      .concat(fields).join("|");
  }

  // Not `crypto.randomUUID`, which plain HTTP does not have.
  function submitId() {
    return Array.from(crypto.getRandomValues(new Uint32Array(3)), function (n) { return n.toString(36); }).join("");
  }

  // Saves the text while it differs from what the server sent, puts it back on
  // the next visit and forgets it once the server took it.
  function drafts(area, form, root, label) {
    // Not `form.action`, which a field of that name would shadow.
    const action = form.getAttribute("action");
    const key = draftKey(area, action);
    const baseHash = hashText(area.defaultValue);
    const status = el("span", { role: "status" });
    const restore = el("button", { type: "button", class: "composer-view" }, label("draft-restore"));
    const discard = el("button", { type: "button", class: "composer-view" }, label("draft-discard"));
    const line = el("div", { class: "composer-draft muted" });
    line.append(status, restore, discard);
    root.append(line);

    let timer = null;
    let offered = null;
    let sent = false;

    function say(name) {
      const text = name ? label(name) : "";
      // Rewriting the same text would have it read out again.
      if (status.textContent !== text) status.textContent = text;
      restore.hidden = name !== "draft-older";
      discard.hidden = !name || name === "draft-failed" || name === "draft-signed-out";
      line.hidden = !name;
    }

    function stopTimer() {
      clearTimeout(timer);
      timer = null;
    }

    function signedOut() {
      if (!window.gqDrafts.signedOut()) return false;
      stopTimer();
      offered = null;
      say("draft-signed-out");
      return true;
    }

    function save() {
      stopTimer();
      if (signedOut()) return;
      // An older draft stays until it is restored or discarded.
      if (offered || sent) return;
      const changed = area.value !== area.defaultValue;
      const kept = writeDraft(key, changed ? { text: area.value, baseHash: baseHash, at: Date.now() } : null);
      say(changed ? (kept ? "draft-saved" : "draft-failed") : "");
    }

    function put(text) {
      area.value = text;
      area.dispatchEvent(new Event("input", { bubbles: true }));
    }

    say("");
    const draft = window.gqDrafts.read(key);
    if (draft && draft.text !== area.value) {
      // Put back by itself only over the text it was written on, so an edit
      // made by someone else meanwhile is not silently undone.
      if (draft.baseHash === baseHash && area.value === area.defaultValue) {
        area.value = draft.text;
        say("draft-restored");
      } else {
        offered = draft;
        say("draft-older");
      }
    }

    area.addEventListener("input", function () {
      sent = false;
      stopTimer();
      timer = setTimeout(save, DRAFT_DELAY_MS);
    });
    window.addEventListener("pagehide", function () {
      if (timer) save();
    });
    // Another tab signed out: say it now rather than at the next key.
    window.addEventListener("storage", signedOut);
    // A page kept for Back gets no `storage` events meanwhile.
    window.addEventListener("pageshow", signedOut);
    // On `window`, after every listener that may still cancel the submit.
    window.addEventListener("submit", function (event) {
      if (event.target !== form || event.defaultPrevented) return;
      stopTimer();
      if (window.gqDrafts.signedOut()) return;
      sent = true;
      const changed = area.value !== area.defaultValue;
      // Nothing of the reader's own to lose; an older draft still waits for
      // their decision.
      if (!changed && (offered || !window.gqDrafts.read(key))) return;
      // Kept until `app.js` finds the server's receipt for this id: the session
      // may have expired, or someone else changed the text first.
      const id = submitId();
      writeDraft(key, { text: area.value, baseHash: baseHash, at: Date.now(), sent: id });
      form.setAttribute("action", action + "?draft=" + id);
    });
    restore.addEventListener("click", function () {
      const text = offered.text;
      offered = null;
      put(text);
      area.focus();
    });
    discard.addEventListener("click", function () {
      // Discarding an offered draft leaves what is in the box alone.
      if (!offered) {
        put(area.defaultValue);
      }
      stopTimer();
      offered = null;
      writeDraft(key, null);
      say("");
      area.focus();
    });
  }

  function enhance(area) {
    const id = area.id;
    const form = area.form;
    const csrf = form && form.querySelector('input[name="csrf"]');
    if (!id || !csrf || !area.dataset.previewUrl) return;
    const label = function (name) { return LABELS[name] || name; };

    const root = el("div", { class: "composer", id: id + "-composer" });
    const tabs = el("div", { class: "composer-tabs", role: "tablist" });
    const write = el("button", { type: "button", class: "composer-tab", role: "tab", id: id + "-tab-write",
      "aria-controls": id, "aria-selected": "true" }, label("write"));
    const preview = el("button", { type: "button", class: "composer-tab", role: "tab", id: id + "-tab-preview",
      "aria-controls": id + "-preview", "aria-selected": "false" }, label("preview"));
    tabs.append(write, preview);

    const toolbar = el("div", { class: "composer-toolbar", role: "toolbar", id: id + "-toolbar",
      "aria-label": label("toolbar"), "aria-controls": id });
    const language = el("select", { class: "composer-language", id: id + "-language",
      "aria-label": label("language"), title: label("language") });
    LANGUAGES.forEach(function (name) {
      language.append(el("option", { value: name }, name || label("no-language")));
    });
    TOOLS.forEach(function (tool) {
      const button = el("button", { type: "button", class: "composer-tool", id: id + "-tool-" + tool.id,
        title: label(tool.id) + hint(tool), "aria-label": label(tool.id) });
      button.append(icon(tool.icon));
      button.addEventListener("click", function () {
        applyTool(area, tool, label, language.value);
      });
      toolbar.append(button);
      if (tool.fence) toolbar.append(language);
    });
    roving(toolbar);

    const pane = el("div", { class: "composer-preview readme", id: id + "-preview", role: "tabpanel",
      "aria-labelledby": id + "-tab-preview" });
    pane.hidden = true;

    const split = el("button", { type: "button", class: "composer-view", "aria-pressed": "false" }, label("split"));
    const full = el("button", { type: "button", class: "composer-view", "aria-pressed": "false",
      title: label("fullscreen") + " (Esc)" }, label("fullscreen"));
    const bar = el("div", { class: "composer-bar" });
    bar.append(tabs, split, full);
    const panes = el("div", { class: "composer-panes" });

    area.parentNode.insertBefore(root, area);
    panes.append(area, pane);
    root.append(bar, toolbar, panes);
    const render = previewer(area, pane, csrf, label);
    suggestions(area, id, label);
    // Missing only if `app.js` did not load.
    if (window.gqDrafts && !area.hasAttribute("data-no-draft")) drafts(area, form, root, label);
    // After `suggestions`, whose list takes Enter first while it is open.
    area.addEventListener("keydown", function (event) {
      if (event.defaultPrevented || event.isComposing) return;
      const tool = shortcut(event);
      if (tool) {
        event.preventDefault();
        applyTool(area, tool, label, language.value);
      } else if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
        event.preventDefault();
        form.requestSubmit();
      } else if (event.key === "Enter" && !event.shiftKey && !event.altKey) {
        if (continueList(area)) event.preventDefault();
      }
    });

    let previewing = false;
    let sideBySide = false;
    let timer = null;
    let restore = null;

    function update() {
      const tabbed = previewing && !sideBySide;
      area.hidden = tabbed;
      toolbar.hidden = tabbed;
      pane.hidden = !previewing && !sideBySide;
      tabs.hidden = sideBySide;
      root.classList.toggle("composer-split", sideBySide);
      // Beside the textarea the preview is not a tab's panel.
      pane.setAttribute("role", sideBySide ? "region" : "tabpanel");
      split.setAttribute("aria-pressed", String(sideBySide));
      write.setAttribute("aria-selected", String(!previewing));
      preview.setAttribute("aria-selected", String(previewing));
      if (!pane.hidden) render();
    }

    write.addEventListener("click", function () {
      previewing = false;
      update();
      area.focus();
    });
    preview.addEventListener("click", function () {
      previewing = true;
      update();
    });
    split.addEventListener("click", function () {
      sideBySide = !sideBySide;
      previewing = false;
      update();
    });
    area.addEventListener("input", function () {
      clearTimeout(timer);
      if (sideBySide) timer = setTimeout(render, LIVE_PREVIEW_DELAY_MS);
    });

    function fullScreen(on) {
      if (on === Boolean(restore)) return;
      root.classList.toggle("composer-full", on);
      full.setAttribute("aria-pressed", String(on));
      if (on) {
        restore = isolate(root);
      } else {
        restore();
        restore = null;
      }
    }

    full.addEventListener("click", function () {
      fullScreen(!restore);
      if (!area.hidden) area.focus();
    });
    root.addEventListener("keydown", function (event) {
      // The suggestion list closes on the first Escape and prevents this one.
      if (event.key !== "Escape" || event.defaultPrevented || !restore) return;
      event.preventDefault();
      fullScreen(false);
      full.focus();
    });
  }

  document.querySelectorAll("textarea[data-composer]").forEach(enhance);
})();
