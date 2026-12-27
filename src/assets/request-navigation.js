(function () {
    const currentPage = () => new URL(location.href);
    const isWorkbenchPage = url => url.pathname === '/quma/mods' && url.searchParams.get('tab') === 'requests';
    const voteToggle = '[data-vote-comment-toggle]';
    const voteField = button => document.getElementById(button.getAttribute('aria-controls'));
    const currentWorkbench = () => document.getElementById('request-workbench');
    let phaseRevision = 0;
    let phaseRequest = null;
    let refreshNeeded = false;

    function refreshPhase() {
        if (phaseRequest || !refreshNeeded) return;
        refreshNeeded = false;
        const workbench = currentWorkbench();
        const link = workbench?.querySelector('[data-request-tab][aria-current="page"]');
        if (link) {
            htmx.ajax('GET', link.getAttribute('hx-get'), { source: link, target: workbench, swap: 'outerHTML' })
                .catch(() => {}); // HTMX reports read errors; keep the action's result visible.
        }
    }

    function showActionFailure(status) {
        const notice = document.getElementById('request-late-feedback');
        if (!notice) return;
        notice.textContent = status >= 400 && status < 500
            ? 'Request action was rejected. Check its current status before retrying.'
            : 'Could not confirm the request action. Check its current status before retrying.';
    }

    function showLateOutcome(xhr) {
        if (xhr.status !== 200) return;
        const notice = document.getElementById('request-late-feedback');
        if (!notice) return;
        const fragment = document.createElement('template');
        fragment.innerHTML = xhr.responseText;
        const feedback = fragment.content.querySelector('#request-feedback');
        if (!feedback) return;
        // The response confirms the write, not which phase the user wants now.
        notice.replaceChildren(...feedback.childNodes);
        refreshNeeded = true;
    }

    document.addEventListener('htmx:beforeRequest', function (event) {
        const { elt: source, xhr, target } = event.detail;
        const origin = currentWorkbench();
        const create = source.id === 'request-create-form' && target?.id === 'mods-tab-content';
        if (!origin || (!create && (target !== origin || source.closest('#request-workbench') !== origin))) return;
        const phase = source.hasAttribute('data-request-tab');
        const waitingForPhase = !phase && phaseRequest !== null;
        const revision = phase ? ++phaseRevision : phaseRevision;
        if (phase) phaseRequest = xhr;

        // Listen on the original source, which may already be detached. Stop obsolete
        // HTML before HTMX processes the retarget or any out-of-band token fields.
        function guard(load) {
            if (load.detail.xhr !== xhr) return;
            if (!phase && xhr.status >= 400) showActionFailure(xhr.status);
            if (!waitingForPhase && revision === phaseRevision && currentWorkbench() === origin) {
                if (!phase && xhr.status === 200) document.getElementById('request-late-feedback')?.replaceChildren();
                return;
            }
            load.preventDefault();
            if (!phase) showLateOutcome(xhr);
        }
        function finish(done) {
            if (done.detail.xhr !== xhr) return;
            // Transport failures emit afterRequest without a response to guard.
            if (!phase && xhr.status === 0) showActionFailure(0);
            if (phaseRequest === xhr) phaseRequest = null;
            source.removeEventListener('htmx:beforeOnLoad', guard);
            source.removeEventListener('htmx:afterRequest', finish);
            queueMicrotask(refreshPhase);
        }
        source.addEventListener('htmx:beforeOnLoad', guard);
        source.addEventListener('htmx:afterRequest', finish);
    });

    document.addEventListener('click', function (event) {
        const button = event.target.closest(voteToggle);
        if (!button) return;
        const field = voteField(button);
        if (!field) return;
        field.hidden = !field.hidden;
        button.setAttribute('aria-expanded', String(!field.hidden));
        if (!field.hidden) field.querySelector('input').focus();
    });

    document.addEventListener('htmx:afterSwap', function (event) {
        const workbench = currentWorkbench();
        if (!workbench || !event.target.contains(workbench)) return;
        workbench.querySelectorAll(voteToggle).forEach(button => {
            button.setAttribute('aria-expanded', String(voteField(button)?.hidden === false));
        });
        const url = currentPage();
        const shown = workbench.dataset.requestStatus;
        if (!isWorkbenchPage(url) || shown === (url.searchParams.get('request_status') || 'pending')) return;
        // Only a successfully rendered phase changes history. Never store a private HTMX snapshot.
        url.searchParams.set('request_status', shown);
        url.hash = '';
        history.pushState(null, '', url);
    });

    window.addEventListener('popstate', function () {
        const url = currentPage();
        const workbench = currentWorkbench();
        if (isWorkbenchPage(url) && workbench &&
            workbench.dataset.requestStatus !== (url.searchParams.get('request_status') || 'pending')) {
            location.reload();
        }
    });
}());
