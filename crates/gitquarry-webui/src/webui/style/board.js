// Drag and drop for the board, progressive enhancement only: every move it
// makes is also available in each card's menu (up, down, "move to
// column"), which keep working with this file absent.
//
// Reads what `repo::board` renders: `.board-column[data-column-index]`
// holding a `.board-cards` list of `[data-card-id]` cards, and `.board-columns[data-move-url]` with
// the repo in `data-repo`; the CSRF token is the one the card forms already carry. A drop POSTs the same
// form fields the select form sends, plus `position`; on a refusal the card
// goes back where it was and the page reloads to show the real state. A drag
// that ends without a drop puts the card back too, since `dragover` has
// already moved it.
(function () {
  "use strict";
  const board = document.querySelector(".board-columns[data-move-url]");
  if (!board) return;
  const csrf = board.querySelector('input[name="csrf"]');
  if (!csrf) return;

  let dragged = null;
  let origin = null;
  let dropped = false;

  // `next` may have been dragged away by a later move meanwhile.
  function putBack(card, from) {
    const next = from.next && from.next.parentElement === from.list ? from.next : null;
    from.list.insertBefore(card, next);
  }

  function cardsOf(column) {
    return Array.from(column.querySelectorAll(".board-cards > [data-card-id]"));
  }

  // The card the pointer is above, so the dragged one lands before it.
  function insertionPoint(column, y) {
    return cardsOf(column).find(function (card) {
      if (card === dragged) return false;
      const box = card.getBoundingClientRect();
      return y < box.top + box.height / 2;
    });
  }

  board.addEventListener("dragstart", function (event) {
    const card = event.target.closest && event.target.closest("[data-card-id]");
    if (!card) return;
    dragged = card;
    dropped = false;
    origin = { column: card.closest(".board-column"), list: card.parentElement, next: card.nextElementSibling };
    event.dataTransfer.effectAllowed = "move";
    event.dataTransfer.setData("text/plain", card.dataset.cardId);
    card.classList.add("dragging");
  });

  board.addEventListener("dragover", function (event) {
    const column = event.target.closest && event.target.closest(".board-column");
    if (!dragged || !column) return;
    event.preventDefault();
    column.classList.add("drop-target");
    const list = column.querySelector(".board-cards");
    list.insertBefore(dragged, insertionPoint(column, event.clientY) || null);
  });

  board.addEventListener("dragleave", function (event) {
    const column = event.target.closest && event.target.closest(".board-column");
    if (column && !column.contains(event.relatedTarget)) column.classList.remove("drop-target");
  });

  function refreshCount(column) {
    const badge = column.querySelector(".board-column-name .badge");
    if (!badge) return;
    const limit = column.dataset.wipLimit;
    const count = column.dataset.cardTotal ? Number(column.dataset.cardTotal) : 0;
    badge.textContent = limit ? count + " / " + limit : String(count);
    const over = limit && count > Number(limit);
    badge.classList.toggle("danger", Boolean(over));
    if (over) badge.title = column.dataset.wipOverTitle;
    else badge.removeAttribute("title");
    column.classList.toggle("wip-over", Boolean(over));
  }

  function adjustTotal(column, delta) {
    column.dataset.cardTotal = String(Number(column.dataset.cardTotal || 0) + delta);
    refreshCount(column);
  }

  board.addEventListener("drop", function (event) {
    const column = event.target.closest && event.target.closest(".board-column");
    if (!dragged || !column) return;
    event.preventDefault();
    dropped = true;
    const card = dragged;
    // `dragend` fires before the answer arrives and clears `origin`.
    const from = origin;
    const position = cardsOf(column).indexOf(card);
    const body = new URLSearchParams({
      repo: board.dataset.repo,
      csrf: csrf.value,
      card_id: card.dataset.cardId,
      to_column: column.dataset.columnIndex,
      position: String(position),
    });
    fetch(board.dataset.moveUrl, {
      method: "POST",
      body: body,
      credentials: "same-origin",
      headers: { "x-gq-async": "1" },
    }).then(function (response) {
      if (!response.ok) throw new Error(String(response.status));
      if (from.column !== column) {
        adjustTotal(from.column, -1);
        adjustTotal(column, 1);
      }
    }).catch(function () {
      putBack(card, from);
      window.location.reload();
    });
  });

  board.addEventListener("dragend", function () {
    if (dragged) {
      dragged.classList.remove("dragging");
      if (!dropped) putBack(dragged, origin);
    }
    board.querySelectorAll(".drop-target").forEach(function (c) { c.classList.remove("drop-target"); });
    dragged = null;
    origin = null;
  });
})();
