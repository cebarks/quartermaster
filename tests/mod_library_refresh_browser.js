// Private-fixture browser harness. Inject via agent_browser eval; uses the real vendored HTMX.
// Gate only delivery of real installed-table XHR onload callbacks. No packets/credentials are collected.
(function () {
    const armed = [];
    const held = new Map();
    const waits = new Map();
    const open = XMLHttpRequest.prototype.open;
    const send = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url, ...rest) {
        this.libraryTestPath = new URL(url, location.href).pathname;
        return open.call(this, method, url, ...rest);
    };
    XMLHttpRequest.prototype.send = function (...args) {
        if (this.libraryTestPath === '/quma/api/mods/list' && armed.length) {
            const label = armed.shift();
            const load = this.onload;
            this.onload = event => {
                held.set(label, () => load.call(this, event));
                waits.get(label)?.();
            };
        }
        return send.apply(this, args);
    };
    const gate = {
        arm(label) { armed.push(label); },
        ready(label) { return held.has(label) ? Promise.resolve() : new Promise(resolve => waits.set(label, resolve)); },
        async release(label) {
            await this.ready(label);
            const callback = held.get(label);
            held.delete(label);
            callback();
            await Promise.resolve();
        }
    };
    function set(id, value, event) {
        const control = document.getElementById(id);
        control.value = value;
        control.dispatchEvent(new Event(event, { bubbles: true }));
    }
    function snapshot() {
        const value = id => document.getElementById(id)?.value;
        return {
            rows: [...document.querySelectorAll('#mod-list-table tbody tr')]
                .map(row => row.querySelector('td:first-child a')?.textContent.trim()).filter(Boolean),
            q: value('filter-q'), status: value('filter-status'), group: value('filter-group'),
            sort: value('sort-input'), dir: value('dir-input'),
            url: location.pathname + location.search,
            tabs: [...document.querySelectorAll('.library-tabs a')].map(a => a.getAttribute('href')),
            groupLink: document.querySelector('[data-library-group]')?.getAttribute('href'),
            history: history.length
        };
    }
    function check(state, expected) {
        const params = new URL(state.url, location.origin).searchParams;
        const checks = {};
        for (const [key, value] of Object.entries(expected)) {
            checks[key] = JSON.stringify(state[key]) === JSON.stringify(value);
            if (key !== 'rows') checks['url-' + key] = params.get(key) === value;
        }
        checks.tabs = state.tabs.every(link => {
            const target = new URL(link, location.origin).searchParams;
            return ['q', 'status', 'sort', 'dir', 'group'].every(key => target.get(key) === params.get(key));
        });
        const group = new URL(state.groupLink, location.origin).searchParams;
        checks.groupLink = ['q', 'status', 'sort', 'dir'].every(key => group.get(key) === params.get(key)) && group.get('group') === 'edit';
        return checks;
    }
    async function reverse(kind) {
        gate.arm('A');
        if (kind === 'search-status') set('filter-q', 'a', 'input');
        else document.getElementById('sort-version').click();
        await gate.ready('A');
        gate.arm('B');
        if (kind === 'search-status') set('filter-status', 'disabled', 'change');
        else set('filter-group', 'alpha', 'change');
        await gate.ready('B');
        await gate.release('B');
        const newer = snapshot();
        const controls = [document.getElementById('sort-input'), document.getElementById('dir-input')];
        const rows = document.querySelector('#mod-list-table tbody');
        await gate.release('A');
        const final = snapshot();
        const expected = kind === 'search-status'
            ? { rows: ['Beta (disabled)'], q: 'a', status: 'disabled', sort: 'name', dir: 'asc', group: '' }
            : { rows: ['Alpha'], q: '', status: 'all', sort: 'version', dir: 'asc', group: 'alpha' };
        return { kind, newer, final, newerChecks: check(newer, expected), checks: check(final, expected),
            noStaleOob: controls.every(control => control.isConnected),
            noStaleRows: rows === document.querySelector('#mod-list-table tbody'),
            historyUnchangedByStale: final.history === newer.history };
    }
    async function finishSseRace() {
        await gate.ready('SSE');
        gate.arm('B');
        set('filter-q', 'Beta', 'input');
        await gate.ready('B');
        await gate.release('B');
        const newer = snapshot();
        const controls = [document.getElementById('sort-input'), document.getElementById('dir-input')];
        const rows = document.querySelector('#mod-list-table tbody');
        await gate.release('SSE');
        const final = snapshot();
        return { kind: 'sse-filter', newer, final,
            checks: check(final, { rows: ['Beta (disabled)'], q: 'Beta', status: 'all', sort: 'name', dir: 'asc', group: '' }),
            noStaleOob: controls.every(control => control.isConnected),
            noStaleRows: rows === document.querySelector('#mod-list-table tbody'),
            historyUnchangedByStale: final.history === newer.history };
    }
    let confirms = 0;
    let applies = 0;
    let allowConfirm = false;
    window.confirm = () => { confirms++; return allowConfirm; };
    document.addEventListener('submit', event => {
        if (event.target.getAttribute('action') === '/quma/queue/apply' && !event.defaultPrevented) applies++;
    });
    let oldReview;
    function rememberApply() {
        const button = document.getElementById('apply-protected');
        const section = button.closest('[data-review-scope]');
        oldReview = { scope: section.dataset.reviewScope, digest: section.dataset.reviewDigest };
        button.focus();
        return { focus: document.activeElement.id, enabled: !button.disabled };
    }
    function reviewSnapshot() {
        const button = document.getElementById('apply-protected');
        const section = button?.closest('[data-review-scope]');
        return {
            focus: document.activeElement.id,
            sameScope: section?.dataset.reviewScope === oldReview?.scope,
            sameDigest: section?.dataset.reviewDigest === oldReview?.digest,
            available: !!button && !button.disabled,
            notice: document.getElementById('review-refresh-notice')?.textContent.trim() || '',
            confirms, applies
        };
    }
    function nextReview() {
        return new Promise(resolve => {
            const handler = event => {
                if (event.detail.target?.id !== 'staged-review') return;
                document.removeEventListener('htmx:afterSwap', handler);
                queueMicrotask(() => resolve(reviewSnapshot()));
            };
            document.addEventListener('htmx:afterSwap', handler);
        });
    }
    window.libraryRefreshTest = { gate, snapshot, check, reverse, finishSseRace,
        rememberApply, reviewSnapshot, nextReview,
        allowConfirm() { allowConfirm = true; } };
})();
