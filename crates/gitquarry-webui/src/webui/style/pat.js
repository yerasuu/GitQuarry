// The token forms (`/_account/pat`, `auth/web/pat/view.rs`) work as plain
// HTML: repos, paths and scopes are ordinary controls, and "see what it will
// do" is a submit button the server answers with the summary. This adds what
// a page alone can't: a filter over the repo list, more path rows, and the
// summary kept up to date while the form changes. The wording and the checks
// stay on the server, so the summary never says something a submit would not.
//
// Listeners are delegated on `document`, since `app.js` replaces the whole
// `#pat-body` on every submit.
(function () {
  "use strict";
  const SUMMARY_DELAY_MS = 500;
  let timer = null;
  let sequence = 0;

  // The controls that do nothing without this script ship `hidden`, and the
  // preview button is not needed with it.
  function enhance() {
    document.querySelectorAll("[data-pat-filter], [data-pat-add-path]").forEach((control) => {
      control.hidden = false;
    });
    document.querySelectorAll("[data-pat-preview]").forEach((button) => {
      button.hidden = true;
    });
  }

  // The answer to a submit starts with what it has to say (the outcome, a new
  // secret), which is above the form the reader sent it from.
  function reveal() {
    const message = document.querySelector("#pat-body > .flash, #pat-body > .alert");
    if (!message) return;
    message.tabIndex = -1;
    message.focus({ preventScroll: true });
    message.scrollIntoView({ block: "start" });
  }

  function filterRepos(box) {
    const needle = box.value.trim().toLowerCase();
    box.closest("fieldset").querySelectorAll("[data-pat-repo]").forEach((row) => {
      row.hidden = !row.dataset.patRepo.includes(needle);
    });
  }

  function addPathRow(button) {
    const rows = button.closest("fieldset").querySelectorAll(".pat-path");
    const row = rows[rows.length - 1].cloneNode(true);
    row.querySelectorAll("[name]").forEach((control) => {
      control.name = control.name.replace(/\d+$/, String(rows.length));
      if (control instanceof HTMLSelectElement) {
        control.selectedIndex = 0;
      } else {
        control.value = "";
      }
    });
    button.before(row);
    row.querySelector("select").focus();
  }

  function refreshSummary(form) {
    const body = new URLSearchParams(new FormData(form));
    body.set("preview", "summary");
    // The summary needs no password, half typed or whole.
    body.delete("reauth");
    const asked = ++sequence;
    fetch(form.action, { method: "POST", body, headers: { "X-GQ-Async": "1" } })
      .then((resp) => (resp.ok ? resp.text() : Promise.reject(new Error(`summary failed: ${resp.status}`))))
      .then((html) => {
        const template = document.createElement("template");
        template.innerHTML = html.trim();
        const summary = template.content.firstElementChild;
        const current = document.getElementById("pat-summary");
        // An answer to an older state of the form, or a sign-in page once the
        // session is over.
        if (asked !== sequence || !current || !summary || summary.id !== "pat-summary") {
          return;
        }
        current.replaceWith(summary);
      })
      // The summary only informs: the submit says what is wrong, if anything.
      .catch((err) => console.error("gitquarry: token summary failed", err));
  }

  function changed(event) {
    const form = event.target.closest(".pat-form");
    if (!form) return;
    if (event.target.matches("[data-pat-filter]")) {
      filterRepos(event.target);
      return;
    }
    clearTimeout(timer);
    timer = setTimeout(() => refreshSummary(form), SUMMARY_DELAY_MS);
  }

  document.addEventListener("input", changed);
  document.addEventListener("submit", (event) => {
    if (event.target.closest(".pat-form")) {
      // The answer brings its own summary.
      clearTimeout(timer);
      sequence++;
    }
  });
  document.addEventListener("keydown", (event) => {
    // Enter in the filter would create the token.
    if (event.key === "Enter" && event.target.matches("[data-pat-filter]")) {
      event.preventDefault();
    }
  });
  document.addEventListener("click", (event) => {
    const button = event.target.closest("[data-pat-add-path]");
    if (button) addPathRow(button);
  });

  enhance();
  const page = document.getElementById("pat-body");
  if (page) {
    new MutationObserver(() => {
      enhance();
      reveal();
    }).observe(page.parentElement, { childList: true });
  }
})();
