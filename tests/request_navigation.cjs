const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

function events(properties = {}) {
    const handlers = new Map();
    return {
        ...properties,
        addEventListener(type, callback) {
            if (!handlers.has(type)) handlers.set(type, new Set());
            handlers.get(type).add(callback);
        },
        removeEventListener(type, callback) { handlers.get(type)?.delete(callback); },
        fire(type, detail) {
            const event = { target: this, detail, preventDefault() { this.defaultPrevented = true; } };
            handlers.get(type)?.forEach(callback => callback(event));
            return event;
        },
    };
}

function workbench() {
    const reads = [];
    const outcome = { textContent: 'Staged exact pin' };
    const notice = { replaceChildren(...children) { notice.children = children; } };
    const document = events({
        getElementById(id) {
            if (id === 'request-workbench') return shown;
            if (id === 'request-late-feedback') return notice;
        },
        createElement(tag) {
            assert.equal(tag, 'template');
            return { content: { querySelector: () => ({ childNodes: [outcome] }) } };
        },
    });
    const source = (parent, phase) => events({
        closest(selector) { return selector === '#request-workbench' ? parent : null; },
        hasAttribute(name) { return name === 'data-request-tab' && Boolean(phase); },
        getAttribute(name) {
            if (name === 'hx-get' && phase) return '/quma/api/requests/tab?status=' + phase;
        },
    });
    const panel = phase => ({
        id: 'request-workbench',
        querySelector() { return source(this, phase); },
    });
    let shown = panel('approved');
    vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../src/assets/request-navigation.js'), 'utf8'), {
        document, window: events(), queueMicrotask,
        htmx: { ajax(verb, url, options) { reads.push({ verb, url, target: options.target }); return Promise.resolve(); } },
    });

    return {
        start(phase, status = 200) {
            const elt = source(shown, phase);
            const xhr = { status, responseText: '<div id="request-feedback">Staged exact pin</div>' };
            const detail = { elt, target: shown, xhr };
            document.fire('htmx:beforeRequest', detail);
            return {
                receive: () => elt.fire('htmx:beforeOnLoad', detail).defaultPrevented === true,
                finish: () => elt.fire('htmx:afterRequest', detail),
            };
        },
        show(phase) { shown = panel(phase); },
        current: () => shown,
        reads, notice, outcome,
    };
}

for (const stageFirst of [false, true]) {
    test(`a late stage refreshes only the chosen phase (${stageFirst ? 'navigation still in flight' : 'old source detached'})`, async () => {
        const app = workbench();
        const stage = app.start();
        const pending = app.start('pending');
        function finishNavigation() {
            assert.equal(pending.receive(), false, 'the newest phase owns its response');
            app.show('pending');
            pending.finish();
        }
        if (!stageFirst) finishNavigation();
        assert.equal(stage.receive(), true, 'skip superseded HTML and OOB before HTMX handles them');
        stage.finish();
        await Promise.resolve();
        if (stageFirst) {
            assert.equal(app.reads.length, 0, 'do not refresh the old phase while the chosen one loads');
            finishNavigation();
            await Promise.resolve();
        }
        assert.deepEqual(app.reads, [{ verb: 'GET', url: '/quma/api/requests/tab?status=pending', target: app.current() }]);
        assert.deepEqual(app.notice.children, [app.outcome]);
    });
}

for (const refusalFirst of [false, true]) {
    test(`a late Request refusal stays visible (${refusalFirst ? 'navigation still in flight' : 'old source detached'})`, async () => {
        const app = workbench();
        const refusal = app.start(undefined, 400);
        const pending = app.start('pending');
        function finishNavigation() {
            assert.equal(pending.receive(), false, 'the newest phase owns its response');
            app.show('pending');
            pending.finish();
        }
        if (!refusalFirst) finishNavigation();
        const panel = app.current();
        assert.equal(refusal.receive(), true, 'no stale HTML or OOB on a refusal');
        refusal.finish();
        assert.equal(app.current(), panel);
        if (refusalFirst) finishNavigation();
        await Promise.resolve();
        assert.equal(app.notice.textContent, 'Request action was rejected. Check its current status before retrying.');
        assert.deepEqual(app.reads, [], 'a refusal does not replay the action or refresh the phase');
    });
}

test('an unknown Request result asks the user to check after a network failure', async () => {
    const app = workbench();
    const action = app.start(undefined, 0);
    const pending = app.start('pending');
    assert.equal(pending.receive(), false);
    app.show('pending');
    pending.finish();
    action.finish(); // HTMX gets afterRequest, not beforeOnLoad, on transport failure.
    await Promise.resolve();
    assert.equal(app.notice.textContent, 'Could not confirm the request action. Check its current status before retrying.');
    assert.deepEqual(app.reads, []);
});

test('an older phase load cannot replace the newer phase or project its fields', () => {
    const app = workbench();
    const pending = app.start('pending');
    const history = app.start('completed');
    assert.equal(pending.receive(), true);
    pending.finish();
    assert.equal(history.receive(), false);
    history.finish();
});

test('a current action keeps the ordinary HTMX response', async () => {
    const app = workbench();
    const action = app.start();
    assert.equal(action.receive(), false);
    action.finish();
    await Promise.resolve();
    assert.equal(app.reads.length, 0);
});
