// Progressive enhancement only: every form this file touches still works
// as a plain full-page POST/GET without it (see e.g. `actions.rs`'s
// star/watch buttons, or `repo::handler_index`'s search form) -- this just
// intercepts the interaction and asks the server for a fragment instead of
// a whole new page. Two shapes, both delegated on `document` rather than
// bound per-element (so a form swapped in below is still covered without
// re-binding anything):
//   - `form[data-async]`: submit POSTs via fetch(), server's fragment
//     *replaces the form itself* (see `<form data-async>` in `actions.rs`/
//     `theme_pref.rs`) -- unless the form also has `data-async-target`
//     (a selector), in which case *that* element gets replaced instead
//     (see `merges/mod.rs`'s `#mr-actions`: closing an MR changes the status
//     line and which button shows next, not just the clicked button's own
//     label, so more than the form itself has to refresh) -- and/or
//     `data-async-extra-target` (another selector) for a *second*, disjoint
//     element the response's second root element replaces (see
//     `actions.rs`'s star/watch buttons: the button lives in the header,
//     the count it affects lives in the sidebar, too far apart for one
//     swap to reach both).
//   - `form[data-live-search="#target"]`: typing (debounced) *and* a
//     normal submit both fetch() a GET and drop the fragment into
//     `target`'s innerHTML instead -- the form itself (the search box)
//     stays put, only the results container gets replaced.
//
// CSRF: the token already sits in a `data-async` form's own hidden `csrf`
// input (`FormData(form)` picks it up like a normal submit would) -- this
// file never takes it from `document.cookie` (the session cookie is
// `HttpOnly`, it couldn't anyway). `data-live-search` never needs one -- listing repos
// has no side effect to protect.
//
// A third, unrelated shape: `[data-secret-copy]` (see `page_chrome::secret_field`)
// -- click writes the hidden value to the clipboard, without uncovering it,
// and briefly swaps the button's own text for `data-copied-label`. Without
// this file the value is still behind its `<details>`; only copying is lost.
//
// A fourth: `[data-toggle-rows]` (`annotated_diff.rs`'s per-hunk collapse)
// -- click flips `hidden` on every `tr[data-rows-group]` sharing its value
// and its own `aria-expanded`. Also purely additive/opt-in, same reasoning
// as the copy button.
//
// A fifth: `form[data-confirm="message"]` -- a plain `confirm()` prompt in
// front of a one-click irreversible action that isn't already behind a
// type-the-name modal (mirror delete, comment delete, MR merge). Native
// `confirm()` rather than a `styler` modal: these are single table-row/
// inline buttons, not a whole section worth a modal's own markup.
//
// A sixth: `details.dropdown` (the account menu, the repo header's ref
// switcher) -- opening/closing on a click of its own `<summary>` is native,
// no JS needed there at all, but closing on a click *outside* it isn't a
// native `<details>` behavior, so left alone every dropdown would stay
// open until its own summary was clicked again. Purely additive on top of
// what already works with JS off: nothing here is needed to open or use
// one, only to auto-close it.

// Renders in-place via styler's own toast (top-right, auto-dismissing)
// instead of a native `alert()` -- a native dialog blocks the main thread
// and reads as "another window" popping up, exactly what a `data-async`
// form is meant to avoid by not doing a real page navigation on submit.
// `message` defaults to `page_chrome::layout`'s `data-error-generic`
// (`gitquarry_i18n::web::chrome::async_request_failed`, the same idiom as
// `data-confirm`'s messages) -- only used when the caller has no more
// specific text of its own, e.g. a network failure with no response body
// to read one from at all. Whenever a response body *is* available (see
// `extractFlashMessage` below), that's the one message this app already
// writes for "your last action failed" (`webui::error::AppError`'s own
// `render_flash(Flash::Err(...))`), so the toast says the same thing the
// inline `.flash-err` banner would have on a plain, non-async submit of
// the same failure -- one authored message, two delivery mechanisms,
// instead of a second, generic one invented just for the async path.
function showErrorToast(message) {
  const text = message || document.body.dataset.errorGeneric || "something went wrong, try again";
  if (window.Styler && typeof window.Styler.toast === "function") {
    window.Styler.toast({ message: text, type: "error" });
  } else {
    console.error("gitquarry:", text);
  }
}

// Pulls the message back out of `flash::render_flash(Flash::Err(...))`'s
// own markup (`<p class="... flash-err"><span>{message}</span>...`) -- see
// `AppError::into_response` (`webui/error.rs`), which always renders this
// on a failed request's body, `data-async` or not. Returns `null` (not the
// generic fallback) when the body isn't that shape at all, so the caller
// can tell "no message here" apart from "the message was empty".
function extractFlashMessage(html) {
  const template = document.createElement("template");
  template.innerHTML = html;
  const span = template.content.querySelector(".flash-err span");
  return span ? span.textContent.trim() || null : null;
}

class AsyncRequestError extends Error {
  constructor(status, body) {
    super(`request failed: ${status}`);
    this.body = body;
  }
}

function fetchFragment(url, init, onHtml, onError) {
  fetch(url, init)
    .then((resp) =>
      resp.ok
        ? resp.text()
        : resp.text().then((body) => Promise.reject(new AsyncRequestError(resp.status, body))),
    )
    .then((html) => {
      try {
        onHtml(html);
      } catch (err) {
        // The request itself succeeded -- the server already applied
        // whatever it was asked to -- so a bug in *this* callback (an
        // unexpected fragment shape, a selector that no longer matches)
        // must not fall into the `catch` below: that one means the request
        // failed and is what triggers `onError`'s optimistic-UI rollback,
        // which would be wrong here since nothing needs undoing.
        console.error("gitquarry: fragment handler failed", err);
      }
    })
    .catch((err) => {
      console.error("gitquarry: async request failed", err);
      if (onError) {
        // A network failure (offline, DNS, CORS) never reached the server
        // at all, so there's no `AppError`-authored body to read a message
        // from -- `onError` gets `null` and its caller falls back to the
        // generic string.
        onError(err instanceof AsyncRequestError ? extractFlashMessage(err.body) : null);
      }
    });
}

function runLiveSearch(form) {
  const target = document.querySelector(form.dataset.liveSearch);
  const field = form.querySelector("input[name]");
  if (!target || !field) {
    return;
  }
  const url = new URL(form.action, window.location.href);
  url.searchParams.set(field.name, field.value);
  // Typing fast enough sends overlapping GETs; nothing guarantees they
  // resolve in the order they were sent. `_gqSearchSeq` lives on `target`
  // itself (not `form`) because that's the node a stale response would
  // otherwise stomp -- a slower response for an earlier keystroke arriving
  // after a faster one for a later keystroke is simply dropped.
  const searchSeq = (target._gqSearchSeq = (target._gqSearchSeq || 0) + 1);
  fetchFragment(
    url,
    { headers: { "X-GQ-Async": "1" } },
    (html) => {
      if (target._gqSearchSeq !== searchSeq) {
        return;
      }
      target.innerHTML = html;
    },
    (message) => showErrorToast(message),
  );
}

let liveSearchTimer = null;
document.addEventListener("input", (event) => {
  const form = event.target.closest("form[data-live-search]");
  if (event.target instanceof HTMLInputElement && form) {
    clearTimeout(liveSearchTimer);
    liveSearchTimer = setTimeout(() => runLiveSearch(form), 250);
  }
});

// Changes on every sign-out. A page saves drafts only while it holds the value
// it was loaded with, so neither this document, other tabs nor a page brought
// back from the back/forward cache write a text again after the sign-out.
const SIGN_OUT_KEY = "gq-signed-out";

function storedSignOut() {
  try {
    return localStorage.getItem(SIGN_OUT_KEY);
  } catch (err) {
    // Storage turned off: there are no drafts to protect either.
    console.warn("gitquarry: sign-out mark not read", err);
    return null;
  }
}

const signOutAtLoad = storedSignOut();

const DRAFT_PREFIX = "gq-draft:";
const DRAFT_LIFE_MS = 7 * 24 * 60 * 60 * 1000;

function draftKeys() {
  return Object.keys(localStorage).filter((key) => key.startsWith(DRAFT_PREFIX));
}

// `null` for anything that is not a draft `composer.js` wrote and still
// honours.
function readDraft(key) {
  try {
    const draft = JSON.parse(localStorage.getItem(key));
    const known = draft && typeof draft.text === "string" && typeof draft.baseHash === "string";
    return known && Date.now() - draft.at < DRAFT_LIFE_MS ? draft : null;
  } catch (err) {
    // Storage turned off, or a value something else left there.
    console.warn("gitquarry: draft not read", err);
    return null;
  }
}

// What tells accounts apart in a draft's key; `null` on a signed-out page.
function draftAccount() {
  const profile = document.querySelector('#topbar a[href^="/_profile/"]');
  return profile && profile.getAttribute("href");
}

// On every page, not only those with an editor, so that a text does not outlive
// its term or stay for the next account to use this browser. A signed-out page
// removes no unexpired draft: its session may just have expired, and the text is
// what its author comes back for.
function pruneDrafts() {
  const account = draftAccount();
  try {
    draftKeys()
      .filter((key) => !readDraft(key) || (account && !key.startsWith(`${DRAFT_PREFIX}${account}|`)))
      .forEach((key) => localStorage.removeItem(key));
  } catch (err) {
    console.warn("gitquarry: drafts not pruned", err);
  }
}

// A submitted text stays until the server says it took it, see
// `draft_receipt.rs`: its answer to an accepted submit sets a cookie named after
// the id `composer.js` gave that submit.
function dropAcceptedDrafts() {
  const receipts = document.cookie
    .split("; ")
    .map((cookie) => cookie.split("=")[0])
    .filter((name) => name.startsWith("gq_draft_"));
  if (receipts.length === 0) {
    return;
  }
  try {
    draftKeys()
      .filter((key) => receipts.includes(`gq_draft_${(readDraft(key) || {}).sent}`))
      .forEach((key) => localStorage.removeItem(key));
  } catch (err) {
    console.warn("gitquarry: accepted drafts not removed", err);
  }
  receipts.forEach((name) => {
    document.cookie = `${name}=; Path=/; SameSite=Lax; Max-Age=0`;
  });
}

dropAcceptedDrafts();
pruneDrafts();

// What `composer.js`, loaded after this file, keeps drafts with.
window.gqDrafts = {
  prefix: DRAFT_PREFIX,
  account: draftAccount(),
  read: readDraft,
  signedOut: () => {
    const stored = storedSignOut();
    // Absent once the reader clears the site's data, which is not a sign-out.
    return stored !== null && stored !== signOutAtLoad;
  },
};

// The unsent texts `composer.js` keeps must not stay behind on a shared
// browser.
function forgetDraftsOnSignOut() {
  try {
    // Before the removal, or another tab could save in between.
    localStorage.setItem(SIGN_OUT_KEY, `${Date.now()}-${Math.random()}`);
  } catch (err) {
    console.warn("gitquarry: sign-out mark not written", err);
  }
  try {
    draftKeys().forEach((key) => localStorage.removeItem(key));
  } catch (err) {
    console.warn("gitquarry: drafts not removed", err);
  }
}

document.addEventListener("submit", (event) => {
  const form = event.target;
  if (!(form instanceof HTMLFormElement)) {
    return;
  }
  // `data-confirm="message"`: a native `confirm()` gate in front of an
  // otherwise one-click irreversible action (mirror delete, comment
  // delete, MR merge) -- checked first, ahead of the async/live-search
  // branches below, so declining stops the request before either of
  // those ever sees the submit.
  if (form.hasAttribute("data-confirm") && !window.confirm(form.dataset.confirm)) {
    event.preventDefault();
    return;
  }
  // Signing out here or, in the account's security page, everywhere.
  if (
    form.getAttribute("action") === "/_logout" ||
    form.querySelector('input[name="security_action"][value="revoke_sessions"]')
  ) {
    forgetDraftsOnSignOut();
  }
  if (form.hasAttribute("data-live-search")) {
    event.preventDefault();
    clearTimeout(liveSearchTimer);
    runLiveSearch(form);
    return;
  }
  if (!form.hasAttribute("data-async")) {
    return;
  }
  event.preventDefault();
  // `URLSearchParams`, not a raw `FormData`: `fetch()` serializes a
  // `FormData` body as `multipart/form-data`, but every server handler on
  // the other end of a `data-async` form is `axum::extract::Form<T>`,
  // which only accepts `application/x-www-form-urlencoded` and 415s
  // anything else -- `fetch()` sets that content-type automatically for a
  // `URLSearchParams` body, so this needs no header of its own. Safe here
  // specifically because no `data-async` form has a file input (checked --
  // urlencoded can't carry one; a future one would need `Multipart` server
  // -side and a different client path, same as the plain-POST upload forms
  // already use).
  const body = new URLSearchParams(new FormData(form));
  // A form with more than one named submit button (the theme toggle: one
  // `<form>`, two buttons) needs the *clicked* one's name/value in the
  // body -- `new FormData(form)` alone doesn't reliably carry that across
  // browsers, `event.submitter` (the button that triggered this submit) is
  // the well-supported way to get it.
  if (event.submitter && event.submitter.name) {
    body.set(event.submitter.name, event.submitter.value);
  }
  const htmlAttr = form.dataset.htmlAttr;
  const pickedValue = event.submitter && event.submitter.value;
  const classTarget = form.dataset.classTarget && document.querySelector(form.dataset.classTarget);
  const classValue = form.dataset.classValue;
  const toggleLabel = form.dataset.toggleLabel;
  const labelEl = form.querySelector(".btn-label");
  const optimisticDeltaAttr = form.dataset.optimisticDelta;
  const optimisticDelta = Number(optimisticDeltaAttr);
  const optimisticEl = form.dataset.optimisticTarget && document.querySelector(form.dataset.optimisticTarget);
  const targetSelector = form.dataset.asyncTarget;
  const extraTargetSelector = form.dataset.asyncExtraTarget;
  const target = targetSelector ? document.querySelector(targetSelector) : form;
  const extraTarget = extraTargetSelector ? document.querySelector(extraTargetSelector) : null;
  // Every node this submit will optimistically paint or eventually swap,
  // deduplicated. Locked for the round trip so a *different* form reaching
  // the same node (star + watch both repaint `#community-stats`, the three
  // text-size buttons all repaint `#about-body`, two MR-action forms both
  // repaint `#mr-actions`) can't race this one -- and so a double-click on
  // *this* form's own button can't either, since `form` is always in the
  // set. Replaces the old per-form `_gqRequestSeq` counter, which only
  // caught a form racing itself and only guarded the failure path, not
  // success: a locked node simply refuses a second submit outright, so
  // there's no "which of two in-flight responses wins" question left to
  // get half-answered.
  const lockedNodes = Array.from(new Set([form, target, extraTarget, classTarget, optimisticEl].filter(Boolean)));
  if (lockedNodes.some((node) => node._gqLocked)) {
    return;
  }
  lockedNodes.forEach((node) => {
    node._gqLocked = true;
  });
  const unlock = () => {
    lockedNodes.forEach((node) => {
      node._gqLocked = false;
    });
  };
  // `data-html-attr` (theme/density toggles): flip `<html>`'s own attribute
  // the instant the button's clicked -- everything either one affects is
  // plain CSS keyed off that attribute (colors/spacing, and now syntax
  // highlighting too, see `repo/blob.rs`'s own doc comment on why it no
  // longer bakes a theme into rendered HTML), so this alone is the whole
  // repaint. The fetch below still persists the pick server-side (the
  // cookie, so it's still picked on the next full page load too) and
  // swaps the button pair same as any other data-async form.
  const originalHtmlAttrValue = htmlAttr ? document.documentElement.getAttribute(htmlAttr) : null;
  if (htmlAttr && pickedValue) {
    document.documentElement.setAttribute(htmlAttr, pickedValue);
  }
  // `data-class-target`/`data-class-value` (text-size, see `text_size.rs`):
  // same "paint it before the round trip" idea as `data-html-attr` above,
  // for a preference that's scoped to one element's class rather than an
  // attribute on `<html>` -- text-size only affects the summary tab's
  // body, not the whole page, so there's no single global attribute for it
  // to piggyback on. `!== undefined`, not a truthiness check: the "medium"
  // size's class is the empty string, which is a real, intentional value
  // here (it clears the class), not a missing one.
  const originalClassName = classTarget ? classTarget.className : null;
  if (classTarget && classValue !== undefined) {
    classTarget.className = classValue;
  }
  // `data-toggle-label`/`data-optimistic-target`/`data-optimistic-delta`
  // (star/watch, see `actions.rs`): same "paint it before the round trip"
  // idea as `data-html-attr` above, for a toggle whose repaint isn't pure
  // CSS -- the button's own label text and a count shown elsewhere on the
  // page. Flips the `.btn-label` text against its own stored opposite and
  // nudges the count target by `delta`. The lock above already rules out a
  // second submit touching these same nodes before this one settles, so
  // there's no concurrent guess to defend against here anymore.
  const originalLabelText = labelEl ? labelEl.textContent : null;
  if (toggleLabel && labelEl) {
    form.dataset.toggleLabel = originalLabelText;
    labelEl.textContent = toggleLabel;
  }
  const originalOptimisticText = optimisticEl ? optimisticEl.textContent : null;
  if (optimisticEl && Number.isFinite(optimisticDelta)) {
    optimisticEl.textContent = String(Number(originalOptimisticText) + optimisticDelta);
    form.dataset.optimisticDelta = String(-optimisticDelta);
  }
  // `data-async-extra-target` (star/watch, see `actions.rs`): for a button
  // whose toggle also has to repaint a count shown somewhere else on the
  // page (the sidebar's star/watcher tally, nowhere near the button itself
  // in the DOM), the server's fragment response carries a *second* root
  // element after the primary one -- that second element replaces this
  // selector, independently of whatever the primary swap above targets.
  // Every other data-async form leaves this attribute unset, so its
  // response is still exactly one element and this branch never runs.
  fetchFragment(
    form.action,
    { method: form.method || "POST", body, headers: { "X-GQ-Async": "1" } },
    (html) => {
      unlock();
      const template = document.createElement("template");
      template.innerHTML = html.trim();
      const replacement = template.content.firstElementChild;
      if (!replacement) {
        return;
      }
      const extraReplacement = extraTargetSelector ? replacement.nextElementSibling : null;
      if (target) {
        target.replaceWith(replacement);
      }
      if (extraTarget && extraReplacement) {
        extraTarget.replaceWith(extraReplacement);
      }
    },
    // A failed request otherwise leaves every optimistic paint above
    // (label, count, html/class attribute) stuck in the guessed state with
    // no visible error. Every optimistic branch here recorded its own prior
    // value, so the honest fix is to put each one back and surface the
    // failure in place, not to bounce the user off the page they were just on.
    (message) => {
      unlock();
      if (htmlAttr) {
        if (originalHtmlAttrValue === null) {
          document.documentElement.removeAttribute(htmlAttr);
        } else {
          document.documentElement.setAttribute(htmlAttr, originalHtmlAttrValue);
        }
      }
      if (classTarget) {
        classTarget.className = originalClassName;
      }
      if (labelEl && originalLabelText !== null) {
        labelEl.textContent = originalLabelText;
        // `toggleLabel` is `undefined` when the form never had
        // `data-toggle-label` set in the first place -- `dataset` coerces
        // `undefined` to the literal string `"undefined"`, so an absent
        // original is a `delete`, not an assignment.
        if (toggleLabel === undefined) {
          delete form.dataset.toggleLabel;
        } else {
          form.dataset.toggleLabel = toggleLabel;
        }
      }
      if (optimisticEl && originalOptimisticText !== null) {
        optimisticEl.textContent = originalOptimisticText;
        if (optimisticDeltaAttr === undefined) {
          delete form.dataset.optimisticDelta;
        } else {
          form.dataset.optimisticDelta = optimisticDeltaAttr;
        }
      }
      showErrorToast(message);
    },
  );
});

document.addEventListener("click", (event) => {
  document.querySelectorAll("details.dropdown[open]").forEach((details) => {
    // A click anywhere *inside* the dropdown (its own summary, or a link
    // in the menu) is left alone -- clicking its own summary is the native
    // toggle's job, not this handler's, and this only ever closes a
    // dropdown from a click that landed outside it entirely.
    if (!details.contains(event.target)) {
      details.removeAttribute("open");
    }
  });
});

// Hidden secrets (`page_chrome::secret_field`): the value is the text of a
// closed `<details>`. These classes uncover the buttons that need scripts; the
// clipboard also needs a secure context.
document.documentElement.classList.add("has-js");
if (window.isSecureContext && navigator.clipboard) {
  document.documentElement.classList.add("can-copy");
}

document.addEventListener("click", (event) => {
  const btn = event.target.closest("[data-secret-copy]");
  if (!btn) {
    return;
  }
  const value = btn.closest("[data-secret]").querySelector("details > pre").textContent;
  navigator.clipboard
    .writeText(value.replace(/\n+$/, ""))
    .then(() => {
      const original = btn.textContent;
      btn.textContent = btn.dataset.copiedLabel || original;
      btn.disabled = true;
      setTimeout(() => {
        btn.textContent = original;
        btn.disabled = false;
      }, 1200);
    })
    .catch((err) => {
      console.error("gitquarry: clipboard write failed", err.name);
      showErrorToast();
    });
});

document.addEventListener("click", (event) => {
  const btn = event.target.closest("[data-secret-open]");
  if (!btn) {
    return;
  }
  const uri = btn.closest("[data-secret]").querySelector("[data-secret-uri]").textContent;
  if (uri.startsWith("otpauth://")) {
    window.location.assign(uri);
  }
});

const SECRET_SHOWN_MS = 30000;
const secretTimers = new WeakMap();

// `toggle` doesn't bubble: capturing also covers fragments swapped in later.
document.addEventListener(
  "toggle",
  (event) => {
    const details = event.target;
    if (!details.matches("[data-secret] > details")) {
      return;
    }
    clearTimeout(secretTimers.get(details));
    if (details.open) {
      secretTimers.set(details, setTimeout(() => (details.open = false), SECRET_SHOWN_MS));
    }
  },
  true,
);

function hideSecrets() {
  document.querySelectorAll("[data-secret] > details[open]").forEach((details) => {
    details.open = false;
  });
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    hideSecrets();
  }
});
window.addEventListener("blur", hideSecrets);
// A page restored from the back/forward cache comes back as it was left.
window.addEventListener("pagehide", hideSecrets);

// Per-hunk diff collapse (`annotated_diff.rs`'s `.hunk-toggle`). Not
// `styler`'s `collapse.js`: that wraps content in a `<div class="collapse">`,
// which can't legally sit inside a `<table>` around `<tr>`s. Plain `hidden`
// attribute instead -- same mechanism the phase-2b modal backdrop and
// `styler`'s own `[hidden]`-driven tab panels already rely on.
document.addEventListener("click", (event) => {
  const btn = event.target.closest("[data-toggle-rows]");
  if (!btn) {
    return;
  }
  const expanded = btn.getAttribute("aria-expanded") !== "false";
  document.querySelectorAll(`tr[data-rows-group="${CSS.escape(btn.dataset.toggleRows)}"]`).forEach((row) => {
    row.hidden = expanded;
  });
  btn.setAttribute("aria-expanded", String(!expanded));
});

// Label pills (`components::label_pill`, the repo settings' label preview)
// carry their per-repo colour as `data-label-color` rather than a `style=`
// attribute, which `style-src 'self'` blocks; setting it through the CSSOM
// here is not subject to that directive. Re-run on every inserted subtree
// so a `data-async` fragment swap gets painted too.
function paintLabelColor(el) {
  el.style.setProperty("--label-color", el.dataset.labelColor);
}
document.querySelectorAll("[data-label-color]").forEach(paintLabelColor);
// The swatch beside a label in the issue sidebar's picker is a filled dot of
// the label's colour, painted the same way.
document.querySelectorAll("[data-label-swatch]").forEach((el) => {
  el.style.background = el.dataset.labelSwatch;
});

// The label picker's filter box ships `hidden` (it does nothing without
// this script); showing it and hiding the rows that don't match is the only
// enhancement, the checkboxes post the same without it.
document.querySelectorAll("[data-picker-filter]").forEach((box) => {
  box.hidden = false;
  box.addEventListener("input", () => {
    const needle = box.value.trim().toLowerCase();
    box.closest("form").querySelectorAll("[data-filter-text]").forEach((row) => {
      row.hidden = needle !== "" && !row.dataset.filterText.includes(needle);
    });
  });
});
new MutationObserver((mutations) => {
  mutations.forEach((mutation) => {
    mutation.addedNodes.forEach((node) => {
      if (node.nodeType !== Node.ELEMENT_NODE) {
        return;
      }
      if (node.matches("[data-label-color]")) {
        paintLabelColor(node);
      }
      node.querySelectorAll("[data-label-color]").forEach(paintLabelColor);
    });
  });
}).observe(document.body, { childList: true, subtree: true });

// A fifth shape, run once at load rather than delegated: client-side syntax
// highlighting (`/_assets/hljs.js`, `/_assets/hljs-line-numbers.js`, both
// loaded `defer` ahead of this file -- see `page_chrome/layout.rs`'s `layout()`).
// `repo::blob::render_blob` and every diff renderer
// (`repo::components::color_diff`/`side_by_side_diff`,
// `repo::merges::annotated_diff`) emit plain, unhighlighted
// `<code class="language-*">` -- this is the one place that actually
// tokenizes it, so every page pays one `hljs.highlightAll()` call (a no-op
// scan on a page with no code) instead of duplicating the wiring per view.
//
// `cssSelector` widens `highlightAll()`'s default `pre code` match: diff
// lines wrap their `<code>` in a `<span>`/`<td>`, not a `<pre>`, so the
// default selector would silently skip every one of them.
if (window.hljs) {
  hljs.configure({ cssSelector: 'code[class*="language-"]' });
  hljs.highlightAll();

  // Line numbers only for the blob view's single full-file block (diff
  // lines are already one fragment per line -- numbering them the same way
  // would just repeat what the diff's own gutter already shows). Sync, not
  // the plugin's default async (`setTimeout`) variant: this runs once at
  // load, nothing else needs to happen before the numbered rows exist.
  const blobCode = document.getElementById("blob-code");
  if (blobCode && window.hljs.lineNumbersBlockSync) {
    hljs.lineNumbersBlockSync(blobCode);
    // The plugin numbers rows but doesn't link them -- `blob.rs`'s own
    // permalink convention (`#L42`, also `blame.rs`'s row ids) still needs
    // a real `id` on each row and a real `<a>` a reader can click/copy, so
    // this fills in both from the `data-line-number` the plugin already
    // stamped on each number cell.
    blobCode.querySelectorAll(".hljs-ln-numbers").forEach((cell) => {
      const n = cell.dataset.lineNumber;
      const row = cell.closest("tr");
      if (row) {
        row.id = `L${n}`;
      }
      const numberBox = cell.querySelector(".hljs-ln-n");
      if (numberBox && !numberBox.firstChild) {
        const link = document.createElement("a");
        link.href = `#L${n}`;
        link.textContent = n;
        numberBox.appendChild(link);
      }
    });
    // The target row's real `id` only exists as of the loop above -- a
    // page load that already carried `#L42` in its URL (a shared
    // permalink, not a same-page click) needs its own scroll now, since
    // the browser's own initial scroll-to-fragment ran before this
    // deferred script did.
    if (location.hash) {
      document.getElementById(location.hash.slice(1))?.scrollIntoView();
    }
  }
}

// The issue list's bulk form: the header box that ticks every row, and how
// many are ticked. Both ship `hidden`, since neither does anything without
// this.
document.querySelectorAll("form[data-bulk]").forEach((form) => {
  const rows = form.querySelectorAll('input[name="numbers"]');
  const all = form.querySelector("[data-bulk-all]");
  const count = form.querySelector("[data-bulk-count]");
  const sync = () => {
    const ticked = form.querySelectorAll('input[name="numbers"]:checked').length;
    if (all) {
      all.checked = ticked > 0 && ticked === rows.length;
      all.indeterminate = ticked > 0 && ticked < rows.length;
    }
    if (count) count.textContent = count.dataset.bulkCount.replace("{n}", ticked);
  };
  if (all) {
    all.hidden = rows.length === 0;
    all.addEventListener("change", () => {
      rows.forEach((row) => {
        row.checked = all.checked;
      });
    });
  }
  if (count) count.hidden = false;
  // Runs after the box's own listener above, so it counts the new state.
  form.addEventListener("change", sync);
  // A page restored by "back" keeps its ticks but not this text.
  window.addEventListener("pageshow", sync);
  sync();
});

// Issue-tracker keyboard shortcuts. Every target and every text comes from
// markup the server renders on the issue pages (`data-shortcut`,
// `#issue-shortcuts`); on any other page there is no help panel and nothing
// here binds.
(function () {
  "use strict";
  const help = document.getElementById("issue-shortcuts");
  if (!help) return;
  const SEQUENCE_MS = 1000;
  let pendingG = 0;
  let opener = null;

  function typing(node) {
    if (!(node instanceof Element)) return false;
    return node.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(node.tagName);
  }

  function target(name) {
    return document.querySelector('[data-shortcut="' + name + '"]');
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

  function activate(name) {
    const node = target(name);
    if (!node) return false;
    if (node.tagName === "A") {
      location.assign(node.href);
    } else {
      node.focus();
      node.scrollIntoView({ block: "center" });
    }
    return true;
  }

  help.querySelector("[data-shortcuts-close]")?.addEventListener("click", closeHelp);

  document.addEventListener("keydown", function (event) {
    if (event.key === "Escape" && !help.hidden) {
      closeHelp();
      return;
    }
    if (event.ctrlKey || event.altKey || event.metaKey || event.defaultPrevented) return;
    if (typing(event.target)) return;
    if (document.querySelector(".composer-suggest:not([hidden])")) return;

    const waiting = pendingG && Date.now() - pendingG < SEQUENCE_MS;
    pendingG = 0;
    if (waiting && event.key === "i") {
      if (activate("issues")) event.preventDefault();
      return;
    }
    let handled = false;
    switch (event.key) {
      case "g":
        pendingG = Date.now();
        return;
      case "c":
        handled = activate("new");
        break;
      case "/":
        handled = activate("search");
        break;
      case "e":
        handled = activate("edit");
        break;
      case "?":
        if (help.hidden) openHelp();
        else closeHelp();
        handled = true;
        break;
    }
    // Focusing a field must swallow the key, or it would be typed into it.
    if (handled) event.preventDefault();
  });
})();

// The flash banner's close control is a span (styler's markup contract), so
// Enter/Space must be mapped to the click styler's delegate listens for.
document.addEventListener("keydown", (event) => {
  if (event.key !== "Enter" && event.key !== " ") return;
  const dismiss = event.target.closest && event.target.closest("[data-alert-dismiss]");
  if (!dismiss) return;
  event.preventDefault();
  dismiss.click();
});
