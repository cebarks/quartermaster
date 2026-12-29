// Request-specific progressive enhancement; forms retain their native POST contract.
(function () {
    const stateByRequest = new WeakMap();

    function setExpanded(button, expanded) {
        const detail = document.getElementById(button.getAttribute('aria-controls'));
        if (!detail) return;
        button.setAttribute('aria-expanded', String(expanded));
        // hidden/data attributes are not overwritten by HTMX's class/style settlement.
        detail.hidden = !expanded;
        detail.closest('tbody').dataset.requestExpanded = String(expanded);
    }

    window.toggleRequestDetail = function (id) {
        const button = document.getElementById('request-toggle-' + id);
        if (!button) return;
        const open = button.getAttribute('aria-expanded') !== 'true';
        document.querySelectorAll('[data-request-disclosure]').forEach(function (other) {
            setExpanded(other, other === button && open);
        });
    };

    document.addEventListener('htmx:beforeRequest', function (event) {
        const source = event.detail.elt;
        if (!source.closest('#request-workbench') && source.id !== 'request-create-form') return;
        if (!source.closest('form') && !source.hasAttribute('data-request-tab')) return;
        stateByRequest.set(event.detail.xhr, { create: source.id === 'request-create-form' });
    });

    document.addEventListener('htmx:beforeSwap', function (event) {
        const request = stateByRequest.get(event.detail.xhr);
        const workbench = document.getElementById('request-workbench');
        if (!request || !workbench || !event.detail.shouldSwap) return;
        if (!event.detail.target.contains(workbench)) return;
        const active = document.activeElement;
        const row = active && active.closest('tbody');
        const expanded = workbench.querySelector('[data-request-disclosure][aria-expanded="true"]');
        // Capture at replacement, not send time: the user can keep editing during staging.
        request.saved = {
            active: active,
            id: active && active.id,
            rowId: row && workbench.contains(row) ? row.id : null,
            selection: active && typeof active.selectionStart === 'number'
                ? [active.selectionStart, active.selectionEnd, active.selectionDirection] : null,
            index: row ? Array.from(workbench.querySelectorAll('[data-request-disclosure]'))
                .findIndex(button => row.contains(button)) : -1,
            expanded: expanded && expanded.id,
            drafts: Array.from(workbench.querySelectorAll('[data-request-draft]'))
                .map(input => ({ id: input.id, value: input.value })),
            votes: Array.from(workbench.querySelectorAll('.vote-comment-input'))
                .map(container => ({ id: container.id, hidden: container.hidden }))
        };
    });

    function restoreDrafts(workbench, saved) {
        workbench.querySelectorAll('[data-request-disclosure]').forEach(function (button) {
            setExpanded(button, button.id === saved.expanded);
        });
        saved.drafts.forEach(function (draft) {
            const input = document.getElementById(draft.id);
            if (!input || !workbench.contains(input)) return;
            input.value = draft.value;
            // Vote text has hidden copies in the two native vote forms.
            input.dispatchEvent(new Event('input', { bubbles: true }));
        });
        saved.votes.forEach(function (vote) {
            const container = document.getElementById(vote.id);
            if (container && workbench.contains(container)) container.hidden = vote.hidden;
        });
    }

    function restoreRemovedFocus(workbench, request) {
        const saved = request.saved;
        if (!saved.active || saved.active.isConnected) return;
        const current = document.activeElement;
        // HTMX may already have restored the same ID; initialize its caret
        // after the draft value. A different live focus choice still wins.
        if (current && current !== document.body && current !== document.documentElement
            && (!saved.id || current.id !== saved.id)) return;
        let focus = saved.id && document.getElementById(saved.id);
        if (!focus || !workbench.contains(focus)) {
            const row = saved.rowId && document.getElementById(saved.rowId);
            if (row && workbench.contains(row)) {
                focus = row.querySelector('[data-request-disclosure]');
            } else {
                const toggles = Array.from(workbench.querySelectorAll('[data-request-disclosure]'));
                const result = request.create && workbench.querySelector('[data-request-result]');
                const submitted = result && document.getElementById('request-toggle-' + result.dataset.requestResult);
                focus = submitted || toggles[Math.min(Math.max(saved.index, 0), toggles.length - 1)]
                    || workbench.querySelector('[data-request-tab][aria-current="page"]');
            }
        }
        if (!focus) return;
        focus.focus();
        if (saved.selection && focus.id === saved.id) focus.setSelectionRange(...saved.selection);
    }

    // Initialize the replacement synchronously, once. Never replay this snapshot
    // at settlement: the user may already have edited or focused the new DOM.
    document.addEventListener('htmx:afterSwap', function (event) {
        const request = stateByRequest.get(event.detail.xhr);
        const workbench = document.getElementById('request-workbench');
        if (!request || !request.saved || !workbench || !event.target.contains(workbench)) return;
        stateByRequest.delete(event.detail.xhr);
        restoreDrafts(workbench, request.saved);
        restoreRemovedFocus(workbench, request);
    });

    window.toggleVoteComment = function (_button, id) {
        const element = document.getElementById('vote-comment-' + id);
        element.hidden = !element.hidden;
        if (!element.hidden) element.querySelector('input').focus();
    };

    window.updateVoteComments = function (input, id) {
        const row = document.getElementById('request-' + id);
        if (row) row.querySelectorAll('.vote-comment-field').forEach(function (field) { field.value = input.value; });
    };
})();
