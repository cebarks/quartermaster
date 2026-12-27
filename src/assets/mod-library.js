// Native links own tab navigation; HTMX only enhances installed filtering and live rows.
(function () {
    const aliases = { queue: 'staged', requests: 'requests', groups: 'installed' };
    let normalizing = false;
    function normalizeFragment() {
        const fragment = location.hash.slice(1);
        if (!Object.hasOwn(aliases, fragment)) return false;
        if (normalizing) return true;
        normalizing = true;
        const url = new URL(location.href);
        url.searchParams.set('tab', aliases[fragment]);
        if (fragment === 'groups') url.searchParams.set('group', 'edit');
        url.hash = '';
        // Do not start load-triggered partial requests on the page being replaced.
        document.addEventListener('htmx:beforeRequest', event => event.preventDefault());
        location.replace(url.pathname + url.search);
        return true;
    }
    if (normalizeFragment()) return;
    window.addEventListener('hashchange', normalizeFragment);

    const requests = new WeakMap();
    const focusByRequest = new WeakMap();
    const fields = { q: 'filter-q', status: 'filter-status', group: 'filter-group', sort: 'sort-input', dir: 'dir-input' };
    const defaults = { q: '', status: 'all', group: '', sort: 'name', dir: 'asc' };
    let currentSearch = location.search;
    let intent = controlKey();
    let displayed = intent;
    let revision = 0;
    let serial = 0;
    let latestUser = 0;
    let accepted = 0;
    let pendingUser = null;
    let readingOffers = false;

    function key(values) {
        return JSON.stringify(Object.keys(fields).map(name => String(values[name] ?? defaults[name])));
    }
    function controlKey() {
        return key(Object.fromEntries(Object.entries(fields).map(([name, id]) =>
            [name, document.getElementById(id)?.value ?? defaults[name]])));
    }
    function captureIntent() {
        const next = controlKey();
        if (next !== intent) { intent = next; revision++; }
    }
    function current(request) {
        captureIntent();
        return request.revision === revision && request.key === intent
            && request.serial >= latestUser && request.serial > accepted;
    }

    // Capture before HTMX sends or debounces: later input already supersedes old responses.
    ['input', 'change'].forEach(type => document.addEventListener(type, function (event) {
        if (Object.values(fields).includes(event.target.id)) captureIntent();
    }, true));
    document.addEventListener('click', function (event) {
        const link = event.target.closest('.sortable');
        if (!link?.closest('#mod-list-table')) return;
        const params = new URL(link.href, location.origin).searchParams;
        // New filters/SSE must use the latest chosen sort, not its older OOB projection.
        ['sort', 'dir'].forEach(name => {
            document.getElementById(fields[name]).value = params.get(name) ?? defaults[name];
        });
        captureIntent();
    }, true);

    function syncLinks() {
        document.querySelectorAll('.library-tabs a').forEach(function (link) {
            const url = new URL(location.href);
            url.searchParams.set('tab', new URL(link.href).searchParams.get('tab'));
            url.hash = '';
            link.href = url.pathname + url.search;
        });
        document.querySelectorAll('[data-library-group]').forEach(function (link) {
            const url = new URL(location.href);
            url.searchParams.set('tab', 'installed');
            url.searchParams.set('group', link.dataset.libraryGroup);
            url.hash = '';
            link.href = url.pathname + url.search;
        });
    }

    function projectOffer(row, status) {
        const button = row.querySelector('[data-update-submit]');
        const target = button?.form.querySelector('[name="target"]');
        const hint = row.querySelector('[data-update-hint]');
        const available = status?.status === 'available' && typeof status.target === 'string'
            && status.target.length > 0 && typeof status.version === 'string';
        if (target) {
            target.value = available ? status.target : '';
            target.disabled = button.disabled = !available;
        }
        hint.textContent = available ? `Update available: ${status.version}`
            : status?.status === 'none' ? 'No update offered' : 'Update status unavailable';
        hint.hidden = !button && !available;
    }

    async function refreshOffers() {
        if (readingOffers) return;
        const table = document.getElementById('mod-list-table');
        const rows = table?.querySelectorAll('tr[data-update-row]');
        if (!rows?.length) return;
        const generation = accepted;
        readingOffers = true;
        let statuses;
        try {
            const response = await fetch('/quma/api/mods/update-status', { cache: 'no-store' });
            if (response.ok) statuses = await response.json();
        } catch {
            // No offer is safe to submit when the status could not be read.
        } finally {
            readingOffers = false;
        }
        // A redraw may have settled during this fetch. Drop this entire
        // response and service only the most recent accepted snapshot.
        if (generation !== accepted) { void refreshOffers(); return; }
        if (document.getElementById(table.id) !== table) return;
        rows.forEach(row => {
            if (table.contains(row)) projectOffer(row, statuses?.[row.dataset.updateRow]);
        });
    }

    document.addEventListener('htmx:beforeRequest', function (event) {
        if (event.detail.target?.id !== 'mod-list-table') return;
        captureIntent();
        const { elt: source, xhr, requestConfig: config } = event.detail;
        const foreground = source.id !== 'mod-list-table';
        const params = new URL(config.path, location.origin).searchParams;
        const values = Object.fromEntries(Object.keys(fields).map(name =>
            [name, config.parameters[name] ?? params.get(name) ?? defaults[name]]));
        if (key(values) !== intent || (!foreground && (pendingUser !== null || displayed !== intent))) {
            event.preventDefault();
            return;
        }
        const next = new URL(location.href);
        next.searchParams.set('tab', 'installed');
        Object.entries(values).forEach(([name, value]) => next.searchParams.set(name, value));
        next.hash = '';
        const request = { serial: ++serial, revision, key: intent, foreground, url: next.pathname + next.search };
        requests.set(xhr, request);
        if (foreground) { latestUser = request.serial; pendingUser = request.serial; }

        // A sort source may have been detached by a newer swap. Listen on it directly,
        // before HTMX handles response headers, DOM swaps or out-of-band sort fields.
        function guard(load) {
            if (load.detail.xhr === xhr && !current(request)) load.preventDefault();
        }
        function finish(done) {
            if (done.detail.xhr !== xhr) return;
            if (pendingUser === request.serial) pendingUser = null;
            source.removeEventListener('htmx:beforeOnLoad', guard);
            source.removeEventListener('htmx:afterRequest', finish);
        }
        source.addEventListener('htmx:beforeOnLoad', guard);
        source.addEventListener('htmx:afterRequest', finish);
    });
    window.addEventListener('popstate', function () {
        // Same-document filter history needs fresh server state; native page history does not.
        if (location.search !== currentSearch) location.reload();
    });

    document.addEventListener('htmx:beforeSwap', function (event) {
        const target = event.detail.target;
        if (!event.detail.shouldSwap || !['mod-list-table', 'staged-review'].includes(target.id)) return;
        if (target.id === 'mod-list-table') {
            const request = requests.get(event.detail.xhr);
            if (!request || !current(request)) { event.preventDefault(); return; }
        }
        const active = document.activeElement;
        if (!target.contains(active) || !active.id) return;
        focusByRequest.set(event.detail.xhr, {
            active: active, id: active.id,
            confirm: active.matches('[data-review-confirm]'), review: reviewIdentity(active),
            selection: typeof active.selectionStart === 'number'
                ? [active.selectionStart, active.selectionEnd, active.selectionDirection] : null
        });
    });
    function reviewIdentity(control) {
        const section = control?.closest('[data-review-scope]');
        const scope = section?.dataset.reviewScope;
        const digest = section?.dataset.reviewDigest;
        return scope && digest ? JSON.stringify([scope, digest]) : null;
    }

    document.addEventListener('htmx:afterSwap', function (event) {
        const request = requests.get(event.detail.xhr);
        if (event.detail.target?.id === 'mod-list-table' && request && current(request)) {
            accepted = request.serial;
            displayed = request.key;
            if (request.foreground && request.url !== location.pathname + location.search) {
                history.pushState({ libraryFilter: true }, '', request.url);
                currentSearch = location.search;
            }
            syncLinks();
            void refreshOffers();
        }
        const saved = focusByRequest.get(event.detail.xhr);
        focusByRequest.delete(event.detail.xhr);
        if (!saved || saved.active.isConnected) return;
        const active = document.activeElement;
        if (active && active !== document.body && active !== document.documentElement && active.id !== saved.id) return;
        let replacement = document.getElementById(saved.id);
        if (saved.confirm && (!saved.review || saved.review !== reviewIdentity(replacement)
            || !replacement?.matches('[data-review-confirm]') || replacement.disabled)) {
            const notice = document.getElementById('review-refresh-notice');
            if (notice) notice.textContent = 'Review changed. Inspect the updated batch and choose confirmation again.';
            const heading = document.getElementById('staged-heading');
            if (heading) {
                heading.textContent = 'Review changed — inspect Staged Changes';
                heading.focus();
            } else { replacement?.blur(); }
            return;
        }
        if (replacement?.matches('[data-update-submit]') && replacement.disabled) {
            replacement = replacement.closest('tr')?.querySelector('[data-installed-link]');
        }
        replacement ||= document.getElementById('staged-heading');
        if (!replacement) return;
        replacement.focus({ preventScroll: true });
        if (saved.selection && replacement.id === saved.id) replacement.setSelectionRange(...saved.selection);
    });
    void refreshOffers();
})();
