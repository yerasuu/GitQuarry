//! `gitquarry-tracker`'s own small error-message catalog — a dozen strings
//! its domain layer emits today, copied once from `gitquarry-i18n::shared`
//! rather than depending on that whole crate for a dozen messages
//! (`docs/tracker-binary-split-concept.md`'s own reasoning: depending on
//! `gitquarry-core`'s i18n just for this would reintroduce exactly the
//! dependency the split exists to sever). Same `msg!`-macro shape, En/Es,
//! same "no `_ =>` wildcard" convention.

use gitquarry_i18n::Locale;

gitquarry_i18n::msg!(
    issue_not_found(number: u64) {
        Locale::Es => "no existe la tarea #{number}",
        Locale::En => "no task #{number} exists",
    }
);

gitquarry_i18n::msg!(
    issue_wrong_status() {
        Locale::Es => "esta tarea no está en un estado válido para esa acción",
        Locale::En => "this task isn't in a valid status for that action",
    }
);

gitquarry_i18n::msg!(
    unknown_workflow_state(id: &str) {
        Locale::Es => "no existe el estado \"{id}\" en el flujo de este repo",
        Locale::En => "no state \"{id}\" in this repo's workflow",
    }
);

gitquarry_i18n::msg!(
    unknown_priority(id: &str) {
        Locale::Es => "no existe la prioridad \"{id}\" en este repo",
        Locale::En => "no such priority \"{id}\" on this repo",
    }
);

gitquarry_i18n::msg!(
    unknown_kind(id: &str) {
        Locale::Es => "no existe el tipo \"{id}\" en este repo",
        Locale::En => "no such kind \"{id}\" on this repo",
    }
);

gitquarry_i18n::msg!(
    unknown_label(name: &str) {
        Locale::Es => "no existe la etiqueta \"{name}\" en este repo",
        Locale::En => "no such label \"{name}\" on this repo",
    }
);

gitquarry_i18n::msg!(
    invalid_assignee(username: &str) {
        Locale::Es => "\"{username}\" no se puede asignar en este repo",
        Locale::En => "\"{username}\" can't be assigned on this repo",
    }
);

gitquarry_i18n::msg!(
    milestone_not_found(number: u64) {
        Locale::Es => "no existe el milestone #{number}",
        Locale::En => "no milestone #{number} exists",
    }
);

gitquarry_i18n::msg!(
    milestone_wrong_status() {
        Locale::Es => "este milestone no esta en un estado valido para esa accion",
        Locale::En => "this milestone isn't in a valid status for that action",
    }
);

gitquarry_i18n::msg!(
    milestone_closed(number: u64) {
        Locale::Es => "el milestone #{number} está cerrado: reábrelo para asignarle tareas",
        Locale::En => "milestone #{number} is closed: reopen it to assign tasks to it",
    }
);

gitquarry_i18n::msg!(
    invalid_due_date() {
        Locale::Es => "la fecha de vencimiento debe ser una fecha real con formato AAAA-MM-DD",
        Locale::En => "the due date must be a real date written YYYY-MM-DD",
    }
);
gitquarry_i18n::msg!(
    invalid_start_date() {
        Locale::Es => "la fecha de inicio debe ser una fecha real con formato AAAA-MM-DD",
        Locale::En => "the start date must be a real date written YYYY-MM-DD",
    }
);
gitquarry_i18n::msg!(
    start_after_due() {
        Locale::Es => "la fecha de inicio no puede ser posterior a la de vencimiento",
        Locale::En => "the start date cannot be after the due date",
    }
);

gitquarry_i18n::msg!(
    board_column_not_found() {
        Locale::Es => "esa columna ya no existe",
        Locale::En => "that column no longer exists",
    }
);

gitquarry_i18n::msg!(
    board_column_not_empty() {
        Locale::Es => "mueve o borra las tarjetas de esta columna antes de borrarla",
        Locale::En => "move or remove this column's cards before deleting it",
    }
);

gitquarry_i18n::msg!(
    board_wip_limit_out_of_range(max: u32) {
        Locale::Es => "el limite WIP va de 1 a {max}, o vacio para no tener",
        Locale::En => "the WIP limit is 1 to {max}, or empty for none",
    }
);

gitquarry_i18n::msg!(
    board_card_not_found() {
        Locale::Es => "esa tarjeta ya no existe",
        Locale::En => "that card no longer exists",
    }
);

gitquarry_i18n::msg!(
    board_card_target_not_found() {
        Locale::Es => "esa tarea o ese pull request no existe en este repo",
        Locale::En => "that task or pull request doesn't exist in this repo",
    }
);

gitquarry_i18n::msg!(
    board_card_already_on_board() {
        Locale::Es => "esa tarjeta ya esta en el tablero; muevela en vez de agregarla otra vez",
        Locale::En => "that card is already on the board; move it instead of adding it again",
    }
);

gitquarry_i18n::msg!(
    not_comment_author() {
        Locale::Es => "solo quien escribio el comentario puede editarlo o borrarlo",
        Locale::En => "only the comment's own author can edit or delete it",
    }
);

gitquarry_i18n::msg!(
    relation_to_itself() {
        Locale::Es => "una tarea no puede ser su propio padre ni depender de sí misma",
        Locale::En => "a task can't be its own parent or depend on itself",
    }
);

gitquarry_i18n::msg!(
    relation_unknown_issue(number: u64) {
        Locale::Es => "no existe la tarea #{number} en este repo",
        Locale::En => "no task #{number} on this repo",
    }
);

gitquarry_i18n::msg!(
    relation_listed_twice(number: u64) {
        Locale::Es => "#{number} aparece dos veces entre las dependencias",
        Locale::En => "#{number} is listed twice among the dependencies",
    }
);

gitquarry_i18n::msg!(
    relation_too_many(max: usize) {
        Locale::Es => "demasiadas dependencias (maximo {max} por lista)",
        Locale::En => "too many dependencies (max {max} per list)",
    }
);

gitquarry_i18n::msg!(
    related_to_itself() {
        Locale::Es => "una tarea no puede estar relacionada consigo misma",
        Locale::En => "a task can't be related to itself",
    }
);

gitquarry_i18n::msg!(
    related_named_twice(number: u64) {
        Locale::Es => "#{number} aparece dos veces entre las tareas relacionadas",
        Locale::En => "#{number} is named twice among the related tasks",
    }
);

gitquarry_i18n::msg!(
    related_too_many(number: u64, max: usize) {
        Locale::Es => "#{number} pasaría del máximo de {max} tareas relacionadas",
        Locale::En => "#{number} would go over the maximum of {max} related tasks",
    }
);

gitquarry_i18n::msg!(
    /// See `domain::issue::RelatedEdit::is_moderator`.
    related_forbidden(number: u64) {
        Locale::Es => "#{number} es de otra persona o esta bloqueado: solo un developer del repo o superior puede cambiar con que se relaciona",
        Locale::En => "#{number} was opened by someone else or is locked: only a developer of the repo or above can change what it is related to",
    }
);

gitquarry_i18n::msg!(
    merge_request_not_found(number: u64) {
        Locale::Es => "no existe el merge request !{number}",
        Locale::En => "no merge request !{number} exists",
    }
);

gitquarry_i18n::msg!(
    linked_named_twice(number: u64) {
        Locale::Es => "#{number} aparece dos veces entre las tareas del merge request",
        Locale::En => "#{number} is named twice among the merge request's tasks",
    }
);

gitquarry_i18n::msg!(
    merge_request_too_many_issues(number: u64, max: usize) {
        Locale::Es => "!{number} pasaría del máximo de {max} tareas enlazadas",
        Locale::En => "!{number} would go over the maximum of {max} linked tasks",
    }
);

gitquarry_i18n::msg!(
    issue_too_many_merge_requests(number: u64, max: usize) {
        Locale::Es => "#{number} pasaría del máximo de {max} merge requests enlazados",
        Locale::En => "#{number} would go over the maximum of {max} linked merge requests",
    }
);

gitquarry_i18n::msg!(
    parent_cycle(parent: u64, child: u64) {
        Locale::Es => "#{parent} ya cuelga de #{child}; hacerlo padre de #{child} crearía un ciclo",
        Locale::En => "#{parent} already sits under #{child}; making it the parent of #{child} would form a loop",
    }
);

gitquarry_i18n::msg!(
    parent_chain_too_deep(max: usize) {
        Locale::Es => "la jerarquia por encima de ese padre pasa de {max} niveles",
        Locale::En => "the hierarchy above that parent is deeper than {max} levels",
    }
);

gitquarry_i18n::msg!(
    kind_level_refused(child: u64, child_kind: &str, parent: u64, parent_kind: &str) {
        Locale::Es => "#{child} (tipo \"{child_kind}\") no puede colgar de #{parent} (tipo \"{parent_kind}\"): el tipo de una tarea hija debe tener un nivel mas profundo que el de su padre",
        Locale::En => "#{child} (kind \"{child_kind}\") can't sit under #{parent} (kind \"{parent_kind}\"): a child's kind needs a deeper level than its parent's",
    }
);

gitquarry_i18n::msg!(
    /// [`kind_level_refused`] for an issue that has no number yet.
    new_kind_level_refused(child_kind: &str, parent: u64, parent_kind: &str) {
        Locale::Es => "una tarea de tipo \"{child_kind}\" no puede colgar de #{parent} (tipo \"{parent_kind}\"): el tipo de una tarea hija debe tener un nivel mas profundo que el de su padre",
        Locale::En => "a task of kind \"{child_kind}\" can't sit under #{parent} (kind \"{parent_kind}\"): a child's kind needs a deeper level than its parent's",
    }
);

gitquarry_i18n::msg!(
    estimate_out_of_range(max: u32) {
        Locale::Es => "la estimacion va de 0 a {max} puntos, o vacia para no tener",
        Locale::En => "the estimate is 0 to {max} points, or empty for none",
    }
);

gitquarry_i18n::msg!(
    time_estimate_out_of_range(max: u32) {
        Locale::Es => "el tiempo estimado va de 1 a {max} minutos, o vacío para no tener",
        Locale::En => "the time estimate is 1 to {max} minutes, or empty for none",
    }
);

gitquarry_i18n::msg!(
    relation_target_full(number: u64, max: usize) {
        Locale::Es => "#{number} ya tiene el maximo de {max} dependencias en ese sentido",
        Locale::En => "#{number} already has the maximum of {max} dependencies that way",
    }
);

gitquarry_i18n::msg!(
    /// The mirror write would change an issue the caller couldn't edit
    /// directly; see `domain::issue::edit_relations`.
    relation_other_issue_forbidden(number: u64) {
        Locale::Es => "#{number} es de otra persona o esta bloqueado: solo un developer del repo o superior puede cambiar sus dependencias",
        Locale::En => "#{number} was opened by someone else or is locked: only a developer of the repo or above can change its dependencies",
    }
);

gitquarry_i18n::msg!(
    /// An edit made against a version of the entity that is no longer the
    /// stored one: writing it would silently undo whatever changed since.
    edit_conflict() {
        Locale::Es => "otra edicion cambio esto despues de abrirlo; recarga y vuelve a aplicar tus cambios",
        Locale::En => "another edit changed this after it was opened; reload and apply your changes again",
    }
);

gitquarry_i18n::msg!(
    /// A comment or question written while the issue was confidential, and made
    /// public by somebody who hadn't seen it.
    issue_published_meanwhile() {
        Locale::Es => "la tarea dejó de ser confidencial mientras escribías, así que no se ha guardado: si puede ser público, envíalo otra vez",
        Locale::En => "the task stopped being confidential while you were writing, so this wasn't saved: send it again if it can be public",
    }
);

gitquarry_i18n::msg!(
    issue_publish_unconfirmed() {
        Locale::Es => "para hacer pública una tarea confidencial hay que indicar la versión que se ha visto",
        Locale::En => "making a confidential task public takes the version of it that was seen",
    }
);

gitquarry_i18n::msg!(
    issue_moderation_forbidden() {
        Locale::Es => "solo un developer del repo o superior puede bloquear o fijar una tarea",
        Locale::En => "only a developer of the repo or above can lock or pin a task",
    }
);

gitquarry_i18n::msg!(
    issue_mark_forbidden() {
        Locale::Es => "solo un developer del repo o superior puede cambiar si una tarea es confidencial",
        Locale::En => "only a developer of the repo or above can change whether a task is confidential",
    }
);

gitquarry_i18n::msg!(
    issue_assign_forbidden() {
        Locale::Es => "solo un developer del repo o superior puede asignar una tarea confidencial",
        Locale::En => "only a developer of the repo or above can assign a confidential task",
    }
);

gitquarry_i18n::msg!(
    issue_locked() {
        Locale::Es => "esta tarea está bloqueada: solo un developer del repo o superior puede comentar",
        Locale::En => "this task is locked: only a developer of the repo or above can comment",
    }
);

gitquarry_i18n::msg!(
    pin_limit_reached(max: usize, pinned: &str) {
        Locale::Es => "ya hay {max} tareas fijadas en este repo ({pinned}); desfija una antes",
        Locale::En => "this repo already has {max} pinned tasks ({pinned}); unpin one first",
    }
);

gitquarry_i18n::msg!(
    issue_damaged(numbers: &str) {
        Locale::Es => "no se ha guardado nada: no se puede leer la tarea {numbers}, que está dañada y podría estar enlazada con esta. Hasta que un administrador la repare solo se pueden quitar los vínculos con ella",
        Locale::En => "nothing was saved: task {numbers} is damaged and can't be read, and it may be linked to this one. Until an administrator repairs it, only links to it can be removed",
    }
);

gitquarry_i18n::msg!(
    question_not_found(number: u64) {
        Locale::Es => "no existe esa pregunta en la tarea #{number}",
        Locale::En => "no such question on task #{number}",
    }
);

gitquarry_i18n::msg!(
    /// One answer for an account that doesn't exist, one with no role on the
    /// repo and one that can't see the issue.
    question_invalid_recipient(username: &str) {
        Locale::Es => "no se puede preguntar a \"{username}\" en esta tarea",
        Locale::En => "\"{username}\" can't be asked on this task",
    }
);

gitquarry_i18n::msg!(
    question_ask_forbidden() {
        Locale::Es => "solo pueden preguntar quien abrió la tarea, sus asignados y un developer del repo o superior",
        Locale::En => "only the task's author, its assignees and a developer of the repo or above can ask on it",
    }
);

gitquarry_i18n::msg!(
    question_answer_forbidden() {
        Locale::Es => "solo puede contestar la persona a la que se pregunta",
        Locale::En => "only the person asked can answer",
    }
);

gitquarry_i18n::msg!(
    question_withdraw_forbidden() {
        Locale::Es => "solo pueden retirar la pregunta quien la hizo y un developer del repo o superior",
        Locale::En => "only whoever asked and a developer of the repo or above can withdraw the question",
    }
);

gitquarry_i18n::msg!(
    question_reassign_forbidden() {
        Locale::Es => "solo un developer del repo o superior puede pasar la pregunta a otra persona",
        Locale::En => "only a developer of the repo or above can pass the question to somebody else",
    }
);

gitquarry_i18n::msg!(
    question_not_open() {
        Locale::Es => "la pregunta ya está contestada o retirada",
        Locale::En => "the question was already answered or withdrawn",
    }
);

gitquarry_i18n::msg!(
    question_changed() {
        Locale::Es => "la pregunta cambió mientras tanto; vuelve a cargarla",
        Locale::En => "the question changed meanwhile; load it again",
    }
);

gitquarry_i18n::msg!(
    question_too_many_open(max: usize) {
        Locale::Es => "la tarea ya tiene el máximo de {max} preguntas abiertas",
        Locale::En => "the task already has the maximum of {max} open questions",
    }
);

gitquarry_i18n::msg!(
    question_too_many(max: usize) {
        Locale::Es => "la tarea ya tiene el máximo de {max} preguntas, contando las cerradas",
        Locale::En => "the task already has the maximum of {max} questions, closed ones included",
    }
);

gitquarry_i18n::msg!(
    time_out_of_range(max: u32) {
        Locale::Es => "cada apunte de tiempo va de 1 a {max} minutos",
        Locale::En => "each time entry is 1 to {max} minutes",
    }
);

gitquarry_i18n::msg!(
    time_invalid_day() {
        Locale::Es => "el día tiene que ser una fecha AAAA-MM-DD que no sea futura",
        Locale::En => "the day must be a YYYY-MM-DD date that isn't in the future",
    }
);

gitquarry_i18n::msg!(
    time_log_forbidden() {
        Locale::Es => "solo pueden apuntar tiempo los asignados a la tarea y un developer del repo o superior",
        Locale::En => "only the task's assignees and a developer of the repo or above can log time on it",
    }
);

gitquarry_i18n::msg!(
    /// Also for an entry that whoever asks may not read.
    time_not_found(number: u64) {
        Locale::Es => "no existe ese apunte de tiempo en la tarea #{number}",
        Locale::En => "no such time entry on task #{number}",
    }
);

gitquarry_i18n::msg!(
    time_edit_forbidden() {
        Locale::Es => "solo puede cambiar un apunte de tiempo quien lo hizo",
        Locale::En => "only whoever logged a time entry can change it",
    }
);

gitquarry_i18n::msg!(
    time_changed() {
        Locale::Es => "el apunte de tiempo cambió mientras tanto; vuelve a cargarlo",
        Locale::En => "the time entry changed meanwhile; load it again",
    }
);

gitquarry_i18n::msg!(
    time_too_many(max: usize) {
        Locale::Es => "la tarea ya tiene el máximo de {max} apuntes de tiempo",
        Locale::En => "the task already has the maximum of {max} time entries",
    }
);

gitquarry_i18n::msg!(
    subscription_full() {
        Locale::Es => "esta tarea ya no admite más suscripciones o silencios",
        Locale::En => "this task takes no more subscriptions or mutes",
    }
);
