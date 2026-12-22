// Write/Preview tabs and a small markdown toolbar over a textarea, progressive
// enhancement only: without this file the textarea is a plain field that
// submits as before.
//
// Reads what `repo::issues::composer` renders: `textarea[data-composer]`
// carrying `data-preview-url`, `data-repo` and the localized labels as
// `data-label-*`; the CSRF token is the one the surrounding form already has.
// The preview is the server's own sanitized rendering (`POST
// /_markdown/preview`), so it is inserted as HTML; nothing is rendered here.
// `#` and `@` completion reads `data-issues-suggest-url` and
// `data-users-suggest-url`; suggestions are only ever set as text content.
(function () {
  "use strict";

  const TOOLS = [
    { id: "bold", before: "**", after: "**", sample: "bold", glyph: "B" },
    { id: "italic", before: "_", after: "_", sample: "italic", glyph: "I" },
    { id: "code", before: "`", after: "`", sample: "code", glyph: "<>" },
    { id: "link", before: "[", after: "](https://)", sample: "text", glyph: "\u{1F517}" },
    { id: "list", prefix: "- ", glyph: "\u2022" },
    { id: "quote", prefix: "> ", glyph: "\u201C" },
  ];

  function el(tag, attrs, text) {
    const node = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (key) {
      node.setAttribute(key, attrs[key]);
    });
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function wrapSelection(area, tool) {
    const start = area.selectionStart;
    const end = area.selectionEnd;
    const value = area.value;
    let replacement;
    let selStart;
    let selEnd;
    if (tool.prefix) {
      // Whole lines, so a list or quote over several lines stays one block.
      const from = value.lastIndexOf("\n", start - 1) + 1;
      const lines = value.slice(from, end).split("\n");
      replacement = lines.map(function (line) { return tool.prefix + line; }).join("\n");
      area.setRangeText(replacement, from, end, "select");
      return;
    }
    const chosen = value.slice(start, end) || tool.sample;
    replacement = tool.before + chosen + tool.after;
    selStart = start + tool.before.length;
    selEnd = selStart + chosen.length;
    area.setRangeText(replacement, start, end, "preserve");
    area.setSelectionRange(selStart, selEnd);
  }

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
      area.setRangeText(insert, trigger.start, area.selectionStart, "end");
      close();
      area.focus();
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

  function enhance(area) {
    const id = area.id;
    const form = area.form;
    const csrf = form && form.querySelector('input[name="csrf"]');
    if (!id || !csrf || !area.dataset.previewUrl) return;
    const label = function (name) { return area.getAttribute("data-label-" + name) || name; };

    const root = el("div", { class: "composer", id: id + "-composer" });
    const tabs = el("div", { class: "composer-tabs", role: "tablist" });
    const write = el("button", { type: "button", class: "composer-tab", role: "tab", id: id + "-tab-write",
      "aria-controls": id, "aria-selected": "true" }, label("write"));
    const preview = el("button", { type: "button", class: "composer-tab", role: "tab", id: id + "-tab-preview",
      "aria-controls": id + "-preview", "aria-selected": "false" }, label("preview"));
    tabs.append(write, preview);

    const toolbar = el("div", { class: "composer-toolbar", role: "toolbar", id: id + "-toolbar" });
    TOOLS.forEach(function (tool) {
      const button = el("button", { type: "button", class: "composer-tool", id: id + "-tool-" + tool.id,
        title: label(tool.id), "aria-label": label(tool.id) }, tool.glyph);
      button.addEventListener("click", function () {
        wrapSelection(area, tool);
        area.focus();
      });
      toolbar.append(button);
    });

    const pane = el("div", { class: "composer-preview readme", id: id + "-preview", role: "tabpanel",
      "aria-labelledby": id + "-tab-preview", "aria-live": "polite" });
    pane.hidden = true;

    area.parentNode.insertBefore(root, area);
    root.append(tabs, toolbar, area, pane);
    suggestions(area, id, label);

    let pending = null;

    function show(previewing) {
      area.hidden = previewing;
      toolbar.hidden = previewing;
      pane.hidden = !previewing;
      write.setAttribute("aria-selected", String(!previewing));
      preview.setAttribute("aria-selected", String(previewing));
    }

    write.addEventListener("click", function () {
      if (pending) pending.abort();
      show(false);
      area.focus();
    });

    preview.addEventListener("click", function () {
      show(true);
      if (area.value.trim() === "") {
        pane.textContent = label("empty");
        return;
      }
      pane.textContent = label("loading");
      if (pending) pending.abort();
      pending = new AbortController();
      const body = new URLSearchParams({ repo: area.dataset.repo || "", body: area.value, csrf: csrf.value });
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
          if (error.name !== "AbortError") pane.textContent = label("failed");
        });
    });
  }

  document.querySelectorAll("textarea[data-composer]").forEach(enhance);
})();
