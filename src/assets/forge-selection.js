(function () {
    const searchInput = 'input[data-forge-search]';
    const resultsFor = input => document.querySelector(input.getAttribute('hx-target'));

    function invalidateSearch(input) {
        window.htmx?.trigger(input, 'htmx:abort');
        resultsFor(input)?.replaceChildren();
    }

    // Clear old choices before HTMX's debounce, not when the new response arrives.
    document.addEventListener('input', function (event) {
        const input = event.target;
        if (!input.matches(searchInput)) return;
        invalidateSearch(input);
        if (input.id !== 'mod-search-input') return;
        const form = document.getElementById('request-create-form');
        form.hidden = true;
        document.getElementById('selected-mod-id').value = '';
        document.getElementById('request-create-submit').disabled = true;
        document.getElementById('selected-mod-preview').replaceChildren();
    }, true);

    function searchFailed(event) {
        const input = event.detail.elt;
        if (!input?.matches?.(searchInput)) return;
        const notice = document.createElement('p');
        notice.className = 'text-muted text-sm';
        notice.textContent = 'Search did not complete.';
        const retry = document.createElement('button');
        retry.type = 'button';
        retry.className = 'btn btn-sm btn-outline';
        retry.dataset.retrySearch = '';
        retry.textContent = 'Retry search';
        resultsFor(input)?.replaceChildren(notice, retry);
    }

    for (const type of ['htmx:responseError', 'htmx:sendError', 'htmx:timeout']) {
        document.addEventListener(type, searchFailed);
    }

    document.addEventListener('click', function (event) {
        const retry = event.target.closest('[data-retry-search]');
        if (retry) {
            const input = Array.from(document.querySelectorAll(searchInput))
                .find(input => resultsFor(input)?.contains(retry));
            if (!input) return;
            input.focus();
            invalidateSearch(input);
            window.htmx?.trigger(input, 'retryForgeSearch');
            return;
        }

        const choice = event.target.closest('#search-results button[data-mod-id]');
        if (!choice?.isConnected) return;
        const form = document.getElementById('request-create-form');
        const title = document.createElement('strong');
        title.textContent = choice.dataset.modName;
        const preview = document.getElementById('selected-mod-preview');
        preview.replaceChildren(title, ` (ID: ${choice.dataset.modId}) `);
        const badge = choice.querySelector('.badge');
        if (badge) preview.append(badge.cloneNode(true));
        document.querySelectorAll('#search-results button[data-mod-id]').forEach(button => {
            button.setAttribute('aria-pressed', String(button === choice));
        });
        document.getElementById('selected-mod-id').value = choice.dataset.modId;
        document.getElementById('request-create-submit').disabled = false;
        form.hidden = false;
        document.getElementById('request-reason').focus();
    });
}());
