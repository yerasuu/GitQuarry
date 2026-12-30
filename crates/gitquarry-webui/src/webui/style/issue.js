// The issue pages only, progressive enhancement: saving a sidebar field without
// a reload and keyboard shortcuts.
// Without this file every form posts and reloads as before. Loaded after
// `app.js`, whose functions it uses and whose `data-confirm` gate runs first.
// Every text and URL comes from the markup the server renders.
(function () {
  "use strict";

  const help = document.getElementById("issue-shortcuts");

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
