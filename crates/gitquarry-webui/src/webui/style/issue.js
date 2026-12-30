// The issue pages only, progressive enhancement: keyboard shortcuts. Without
// this file every page works as before. Every text and URL comes from the
// markup the server renders.
(function () {
  "use strict";

  const help = document.getElementById("issue-shortcuts");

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
