// The issue pages only, progressive enhancement: saving a sidebar field without
// a reload, keyboard shortcuts and autocomplete of assignees and issue numbers.
// Without this file every form posts and reloads as before. Loaded after
// `app.js`, whose functions it uses and whose `data-confirm` gate runs first.
// Every text and URL comes from the markup the server renders.
(function () {
  "use strict";

  // ---- Saving without reload ----------------------------------------------
  // The form is posted exactly as the browser would post it (same CSRF field,
  // same server-side checks), and the page it redirects to replaces this one.
  // That page is the server's own, so nothing is built from data here.

  let queue = Promise.resolve();
  let waiting = 0;
  let latest = null;

  function post(form) {
    const action = form.getAttribute("action");
    const body = new URLSearchParams(new FormData(form));
    return function () {
      return fetch(action, { method: "POST", body: body, credentials: "same-origin" }).then(function (response) {
        return response.text().then(function (html) {
          if (response.ok) return { html: html, url: response.url };
          showErrorToast(extractFlashMessage(html));
          return null;
        });
      });
    };
  }

  // Comment boxes and the help panel move over as they are, so that a text
  // being written and the listeners on them survive.
  function swap(result, section) {
    const page = new DOMParser().parseFromString(result.html, "text/html");
    const fresh = page.querySelector(".issue-layout[data-issue]");
    const old = document.querySelector(".issue-layout[data-issue]");
    // A sign-in page, say: show what the server answered with.
    if (!old || !fresh || fresh.dataset.issue !== old.dataset.issue || fresh.dataset.repo !== old.dataset.repo) {
      window.location.assign(result.url);
      return;
    }
    fresh.querySelectorAll("script").forEach(function (node) { node.remove(); });
    const next = document.importNode(fresh, true);
    const focused = document.activeElement;
    old.querySelectorAll("[data-keep]").forEach(function (node) {
      const twin = next.querySelector('[data-keep="' + CSS.escape(node.dataset.keep) + '"]');
      if (twin) twin.replaceWith(node);
    });
    const details = old.querySelector("#issue-details-toggle");
    const nextDetails = next.querySelector("#issue-details-toggle");
    if (details && nextDetails) nextDetails.checked = details.checked;
    old.replaceWith(next);
    enhancePickers(next);
    if (window.hljs) {
      next.querySelectorAll('code[class*="language-"]:not([data-highlighted])').forEach(function (code) {
        window.hljs.highlightElement(code);
      });
    }
    if (next.contains(focused)) {
      focused.focus();
    } else if (section) {
      const target = next.querySelector("#" + CSS.escape(section) + " :is(summary, select, button)");
      if (target) target.focus();
    }
    const flash = page.querySelector(".flash-err span");
    if (flash) {
      showErrorToast(flash.textContent.trim());
    } else if (window.Styler && typeof window.Styler.toast === "function") {
      window.Styler.toast({ message: next.dataset.saved, type: "ok" });
    }
  }

  document.addEventListener("submit", function (event) {
    const form = event.target;
    // `defaultPrevented`: the reader declined the `data-confirm` question.
    if (!(form instanceof HTMLFormElement) || !form.hasAttribute("data-live-save") || event.defaultPrevented) return;
    event.preventDefault();
    if (form.dataset.saving) return;
    form.dataset.saving = "1";
    const holder = form.closest(".sidebar-field");
    const section = holder && holder.id;
    const send = post(form);
    waiting += 1;
    // In order, and only the last answer is shown: it holds every change.
    queue = queue.then(send).then(function (result) {
      if (result) latest = { result: result, section: section };
    }).catch(function (error) {
      console.error("gitquarry: save failed", error);
      showErrorToast();
    }).then(function () {
      delete form.dataset.saving;
      waiting -= 1;
      if (waiting > 0 || !latest) return;
      const done = latest;
      latest = null;
      swap(done.result, done.section);
    });
  });

  // A select saves as it is chosen. Arrowing through a closed one changes it on
  // each key in some browsers, so a keyboard change waits for Enter or for the
  // focus to leave.
  let arrowing = null;
  let pending = null;
  function liveSelect(node) {
    return node instanceof HTMLSelectElement && node.form && node.form.hasAttribute("data-live-save");
  }
  function flush(select) {
    pending = null;
    arrowing = null;
    select.form.requestSubmit();
  }
  document.addEventListener("keydown", function (event) {
    if (!liveSelect(event.target)) return;
    if (event.key === "Enter") {
      if (pending === event.target) {
        event.preventDefault();
        flush(event.target);
      }
    } else if (event.key !== "Tab" && event.key !== "Escape" && event.key !== "Shift") {
      arrowing = event.target;
    }
  });
  document.addEventListener("pointerdown", function () { arrowing = null; });
  document.addEventListener("change", function (event) {
    if (!liveSelect(event.target)) return;
    if (arrowing === event.target) pending = event.target;
    else flush(event.target);
  });
  document.addEventListener("focusout", function (event) {
    if (pending === event.target && pending.isConnected) flush(pending);
  });

  // ---- Autocomplete --------------------------------------------------------
  // The two endpoints are the Markdown editor's: they need a session and view
  // access to the repo, and only name users to who may see them. Suggestions
  // are only ever set as text content and as a field's value.

  const SUGGEST_DELAY_MS = 150;
  const help = document.getElementById("issue-shortcuts");
  const combos = new WeakMap();
  let comboCount = 0;

  // The part of the field being typed: all of it, or the name the caret is in
  // of a comma-separated list.
  function segment(input) {
    const value = input.value;
    if (!input.hasAttribute("data-suggest-list")) return { from: 0, to: value.length };
    const caret = input.selectionStart;
    const from = value.lastIndexOf(",", caret - 1) + 1;
    const comma = value.indexOf(",", caret);
    return { from: caret === 0 ? 0 : from, to: comma === -1 ? value.length : comma };
  }

  function combo(input) {
    const list = document.createElement("ul");
    list.className = "composer-suggest field-suggest";
    list.id = "field-suggest-" + (comboCount += 1);
    list.setAttribute("role", "listbox");
    list.setAttribute("aria-label", input.dataset.suggestLabel || (help && help.dataset.suggestLabel) || "");
    list.hidden = true;
    input.after(list);
    input.setAttribute("autocomplete", "off");
    input.setAttribute("role", "combobox");
    input.setAttribute("aria-autocomplete", "list");
    input.setAttribute("aria-controls", list.id);
    input.setAttribute("aria-expanded", "false");

    let values = [];
    let active = -1;
    let timer = null;
    let request = null;

    function close() {
      clearTimeout(timer);
      if (request) request.abort();
      values = [];
      active = -1;
      list.hidden = true;
      list.textContent = "";
      input.setAttribute("aria-expanded", "false");
      input.removeAttribute("aria-activedescendant");
    }

    // Nothing is chosen until the arrows choose it: Enter on a typed number
    // must submit that number, not the first one that starts with it.
    function highlight(index) {
      active = index;
      Array.from(list.children).forEach(function (node, i) {
        node.setAttribute("aria-selected", String(i === index));
      });
      input.setAttribute("aria-activedescendant", list.children[index].id);
    }

    function choose(index) {
      const value = values[index];
      if (value === undefined) return;
      const part = segment(input);
      const head = input.value.slice(0, part.from);
      const text = (head ? head + " " : "") + value;
      input.value = text + input.value.slice(part.to);
      input.setSelectionRange(text.length, text.length);
      close();
    }

    function render(rows) {
      list.textContent = "";
      values = rows.map(function (row) { return row.value; });
      active = -1;
      rows.forEach(function (row, i) {
        const option = document.createElement("li");
        option.className = "composer-suggest-item";
        option.id = list.id + "-" + i;
        option.setAttribute("role", "option");
        option.setAttribute("aria-selected", "false");
        const key = document.createElement("span");
        key.className = "composer-suggest-key";
        key.textContent = row.value;
        option.append(key);
        if (row.hint) {
          const hint = document.createElement("span");
          hint.className = "composer-suggest-hint";
          hint.textContent = row.hint;
          option.append(hint);
        }
        // mousedown, not click: click would arrive after the field blurred.
        option.addEventListener("mousedown", function (event) {
          event.preventDefault();
          choose(i);
        });
        list.append(option);
      });
      list.hidden = rows.length === 0;
      input.setAttribute("aria-expanded", String(rows.length > 0));
      input.removeAttribute("aria-activedescendant");
    }

    function ask(query) {
      if (request) request.abort();
      request = new AbortController();
      const users = input.dataset.suggestUsers;
      const params = new URLSearchParams({ repo: input.dataset.repo || "", q: query });
      fetch((users || input.dataset.suggestIssues) + "?" + params.toString(), {
        credentials: "same-origin",
        headers: { Accept: "application/json" },
        signal: request.signal,
      })
        .then(function (response) {
          if (!response.ok) throw new Error(String(response.status));
          return response.json();
        })
        .then(function (found) {
          if (document.activeElement !== input) return;
          const part = segment(input);
          const taken = (input.value.slice(0, part.from) + "," + input.value.slice(part.to))
            .split(",").map(function (name) { return name.trim(); });
          render(found.map(function (row) {
            return users ? { value: row.username } : { value: "#" + row.number, hint: row.title };
          }).filter(function (row) {
            return !taken.includes(row.value) && row.value !== "#" + input.dataset.suggestExclude;
          }));
        })
        .catch(function (error) {
          if (error.name !== "AbortError") close();
        });
    }

    function later(anything) {
      const part = segment(input);
      const query = input.value.slice(part.from, part.to).trim();
      close();
      if (query === "" && !anything) return;
      timer = setTimeout(function () { ask(query); }, SUGGEST_DELAY_MS);
    }

    input.addEventListener("keydown", function (event) {
      if (event.isComposing) return;
      if (list.hidden) {
        if (event.key === "ArrowDown") {
          event.preventDefault();
          later(true);
        }
        return;
      }
      if (event.key === "ArrowDown") {
        highlight((active + 1) % values.length);
      } else if (event.key === "ArrowUp") {
        highlight((active <= 0 ? values.length : active) - 1);
      } else if ((event.key === "Enter" || event.key === "Tab") && active >= 0 && !event.ctrlKey && !event.metaKey) {
        choose(active);
      } else if (event.key === "Escape") {
        close();
      } else {
        return;
      }
      event.preventDefault();
    });
    input.addEventListener("blur", close);
    return function () { later(false); };
  }

  // Attached on first focus, so that fields of a swapped-in page get it too.
  document.addEventListener("focusin", function (event) {
    const input = event.target;
    if (input instanceof HTMLInputElement && input.matches("[data-suggest-users], [data-suggest-issues]")
      && !combos.has(input)) {
      combos.set(input, combo(input));
    }
  });
  document.addEventListener("input", function (event) {
    const update = combos.get(event.target);
    if (update) update();
  });

  // ---- Keyboard shortcuts ---------------------------------------------------

  if (!help) return;
  const SEQUENCE_MS = 1000;
  let pendingG = 0;
  let opener = null;

  function typing(node) {
    if (!(node instanceof Element)) return false;
    return node.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(node.tagName);
  }

  function openHelp() {
    opener = document.activeElement;
    help.hidden = false;
    help.focus();
  }

  function closeHelp() {
    help.hidden = true;
    if (opener && opener.focus) opener.focus();
    opener = null;
  }

  // A link is followed, a picker opened, a form's box or a field focused.
  function activate(name) {
    let node = document.querySelector('[data-shortcut="' + name + '"]');
    if (!node) return false;
    // Where the page has the task dialog, "new" opens it.
    const opensDialog = name === "new" && document.querySelector("a[data-task-new]");
    if (opensDialog && document.documentElement.classList.contains("has-task-dialog")) {
      opensDialog.click();
      return true;
    }
    if (node.tagName === "A") {
      window.location.assign(node.href);
      return true;
    }
    if (node.tagName === "DETAILS") {
      node.open = true;
      // On a narrow screen the pickers can be folded under "details".
      const fold = document.getElementById("issue-details-toggle");
      if (fold && node.getClientRects().length === 0) fold.checked = true;
      node = node.querySelector('input:not([type="hidden"]), select');
    } else if (node.tagName === "FORM") {
      node = node.querySelector("textarea");
    }
    if (!node) return false;
    node.focus();
    // A focused field keeps its old caret, at the start: what is typed next
    // would run into the name already there.
    if (node.name === "assignees" && /[^,\s]\s*$/.test(node.value)) node.value = node.value.trimEnd() + ", ";
    if (node.setSelectionRange && node.type === "text") node.setSelectionRange(node.value.length, node.value.length);
    node.scrollIntoView({ block: "center" });
    return true;
  }

  function closePicker(from) {
    const picker = (from instanceof Element && from.closest("details.picker[open]"))
      || document.querySelector("details.picker[open]");
    if (!picker) return false;
    picker.open = false;
    picker.querySelector("summary").focus();
    return true;
  }

  help.querySelector("[data-shortcuts-close]")?.addEventListener("click", closeHelp);

  document.addEventListener("keydown", function (event) {
    if (event.defaultPrevented || event.isComposing) return;
    // Nothing behind an open dialog is reachable, and following a link would
    // lose what was typed in it.
    if (document.querySelector("dialog[open]")) return;
    if (event.key === "Escape") {
      if (!help.hidden) closeHelp();
      else if (closePicker(event.target)) event.preventDefault();
      return;
    }
    // The Markdown editor submits its own box; this is for the other fields of
    // the forms that create or edit an issue.
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
      const form = event.target.form;
      if (form && form.matches(".issue-new, .issue-edit")) {
        event.preventDefault();
        form.requestSubmit();
      }
      return;
    }
    if (event.ctrlKey || event.altKey || event.metaKey) return;
    if (typing(event.target)) return;
    if (document.querySelector(".composer-suggest:not([hidden])")) return;

    const afterG = pendingG && Date.now() - pendingG < SEQUENCE_MS;
    pendingG = 0;
    if (afterG && event.key === "i") {
      if (activate("issues")) event.preventDefault();
      return;
    }
    const targets = { c: "new", "/": "search", e: "edit", a: "assignees", l: "labels", m: "comment" };
    let handled = false;
    if (event.key === "g") {
      pendingG = Date.now();
    } else if (event.key === "?") {
      if (help.hidden) openHelp();
      else closeHelp();
      handled = true;
    } else if (Object.prototype.hasOwnProperty.call(targets, event.key)) {
      handled = activate(targets[event.key]);
    }
    // Focusing a field must swallow the key, or it would be typed into it.
    if (handled) event.preventDefault();
  });
})();
