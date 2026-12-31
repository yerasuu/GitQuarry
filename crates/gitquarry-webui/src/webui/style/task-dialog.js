// The "new task" dialog of the board and the issue list, progressive
// enhancement only: without this file `a[data-task-new]` leads to the
// new-issue page. Reads what `repo::issues::dialog` renders; every text comes
// from that markup and from the server's answers, and is only ever set as text.
// Loaded after `app.js`, whose functions it uses.
(function () {
  "use strict";

  const dialog = document.getElementById("task-dialog");
  if (!dialog || typeof dialog.showModal !== "function") return;
  const form = dialog.querySelector("form");
  const errorLine = dialog.querySelector("[data-task-error]");
  const statusLine = dialog.querySelector("[data-task-status]");
  const createButton = dialog.querySelector("[data-task-create]");
  const existing = dialog.querySelector("[data-task-existing]");
  const heading = dialog.querySelector("#task-dialog-heading");
  document.documentElement.classList.add("has-task-dialog");

  // Where the dialog was opened from. The element is replaced when the page
  // behind is refreshed, so it is remembered by its column too.
  let opener = null;
  let column = "";
  let snapshot = "";
  let busy = false;
  let leaving = false;

  function field(name) {
    return form.elements.namedItem(name);
  }

  // What the reader can change. The box that only says what to do afterwards
  // is not something to lose.
  function state() {
    const data = new URLSearchParams(new FormData(form));
    data.delete("another");
    return data.toString();
  }

  function dirty() {
    return state() !== snapshot;
  }

  function say(line, text) {
    line.textContent = text || "";
    if (line === errorLine) line.hidden = !text;
  }

  // An error stays until it is dismissed.
  function toast(message, type) {
    if (window.Styler && typeof window.Styler.toast === "function") {
      window.Styler.toast({ message: message, type: type, duration: type === "error" ? 0 : 4000 });
    }
  }

  function focusOpener() {
    let node = opener && opener.isConnected ? opener : null;
    if (!node) {
      const selector = column === "" ? "a[data-task-new]" : 'a[data-task-new][data-column="' + CSS.escape(column) + '"]';
      node = document.querySelector(selector);
    }
    if (node) node.focus();
  }

  function setColumn(name, value) {
    const input = field(name);
    input.value = value;
    input.disabled = value === "";
  }

  function writeTab() {
    const tab = dialog.querySelector("#task-body-tab-write");
    if (tab) tab.click();
  }

  function open(link) {
    opener = link;
    column = link.dataset.column || "";
    form.reset();
    setColumn("column", column);
    setColumn("column_name", column === "" ? "" : link.dataset.columnName);
    field("editor").disabled = true;
    heading.textContent = link.dataset.taskHeading || dialog.dataset.heading;
    existing.hidden = column === "";
    say(errorLine, "");
    say(statusLine, "");
    writeTab();
    snapshot = state();
    dialog.showModal();
    field("title").focus();
  }

  function close() {
    dialog.close();
    focusOpener();
  }

  function requestClose() {
    // Closing while the answer is on its way would hide what became of it.
    if (busy) return false;
    if (dirty() && !window.confirm(dialog.dataset.discard)) return false;
    close();
    return true;
  }

  // Replaces what the page lists with the server's current rendering, keeping
  // the elements themselves: `board.js` listens on the row of columns.
  function refresh() {
    return fetch(window.location.href, { credentials: "same-origin" })
      .then(function (response) {
        if (!response.ok) throw new Error(String(response.status));
        return response.text();
      })
      .then(function (html) {
        const page = new DOMParser().parseFromString(html, "text/html");
        const fresh = page.querySelectorAll("[data-task-refresh]");
        const old = document.querySelectorAll("[data-task-refresh]");
        if (fresh.length !== old.length || old.length === 0) throw new Error("page changed");
        old.forEach(function (region, i) {
          const left = region.scrollLeft;
          region.replaceChildren.apply(region, Array.from(fresh[i].childNodes, function (node) {
            return document.importNode(node, true);
          }));
          region.scrollLeft = left;
          enhancePickers(region);
          enhanceBulk(region);
        });
      });
  }

  // The fields a second task most likely shares stay as they are.
  function prepareAnother() {
    ["title", "body", "assignees", "estimate", "priority"].forEach(function (name) {
      field(name).value = "";
    });
    const me = field("assign_me");
    if (me) me.checked = false;
    field("body").dispatchEvent(new Event("input", { bubbles: true }));
    writeTab();
    snapshot = state();
  }

  function created(answer) {
    if (field("another").checked) {
      prepareAnother();
      say(statusLine, answer.message);
      say(errorLine, answer.warning);
      field("title").focus();
    } else {
      close();
      toast(answer.message, "ok");
      if (answer.warning) toast(answer.warning, "error");
    }
    refresh()
      .then(function () {
        if (!dialog.open) focusOpener();
      })
      .catch(function (error) {
        console.error("gitquarry: page not refreshed", error);
        toast(dialog.dataset.stale, "error");
      });
  }

  function send() {
    if (busy) return;
    busy = true;
    createButton.disabled = true;
    say(errorLine, "");
    say(statusLine, "");
    fetch(form.getAttribute("action"), {
      method: "POST",
      body: new URLSearchParams(new FormData(form)),
      credentials: "same-origin",
    })
      .then(function (response) {
        if (!response.ok) {
          return response.text().then(function (html) {
            say(errorLine, extractFlashMessage(html) || dialog.dataset.failed);
          });
        }
        // A sign-in page, say, reached by redirect.
        const type = response.headers.get("content-type") || "";
        if (!type.startsWith("application/json")) {
          say(errorLine, dialog.dataset.signedOut);
          return null;
        }
        return response.json().then(function (answer) {
          busy = false;
          created(answer);
        });
      })
      .catch(function (error) {
        // The task may or may not exist: say so rather than invite a retry.
        console.error("gitquarry: create failed", error);
        say(errorLine, dialog.dataset.unconfirmed);
      })
      .finally(function () {
        busy = false;
        createButton.disabled = false;
      });
  }

  document.addEventListener("click", function (event) {
    const link = event.target.closest && event.target.closest("a[data-task-new]");
    // A modified click still opens the full page elsewhere.
    if (!link || event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    open(link);
  });

  form.addEventListener("submit", function (event) {
    event.preventDefault();
    send();
  });

  dialog.querySelectorAll("[data-task-close]").forEach(function (button) {
    button.addEventListener("click", requestClose);
  });

  dialog.querySelector("[data-task-editor]").addEventListener("click", function () {
    field("editor").disabled = false;
    leaving = true;
    // Not `requestSubmit`: this one is a navigation, not the create above.
    form.submit();
  });

  existing.addEventListener("click", function () {
    const at = column;
    if (!requestClose()) return;
    const details = document.querySelector('details.board-add[data-column="' + CSS.escape(at) + '"]');
    if (!details) return;
    details.open = true;
    details.querySelector("select").focus();
  });

  dialog.addEventListener("keydown", function (event) {
    if (event.defaultPrevented || event.isComposing) return;
    if (event.key === "Escape") {
      // Before the browser's own close, which would not ask.
      event.preventDefault();
      requestClose();
    } else if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      send();
    }
  });

  // A close asked for some other way, such as a phone's back gesture.
  dialog.addEventListener("cancel", function (event) {
    event.preventDefault();
    requestClose();
  });

  window.addEventListener("beforeunload", function (event) {
    if (!leaving && dialog.open && dirty()) event.preventDefault();
  });
  // Back from the full editor, to a page kept as it was left.
  window.addEventListener("pageshow", function () {
    leaving = false;
    field("editor").disabled = true;
  });
})();
