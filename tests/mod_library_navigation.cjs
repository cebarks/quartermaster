// Run with: node --test tests/mod_library_navigation.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');

function events() {
    const handlers = new Map();
    return {
        addEventListener(name, handler) { handlers.set(name, [...(handlers.get(name) || []), handler]); },
        removeEventListener(name, handler) { handlers.set(name, (handlers.get(name) || []).filter(h => h !== handler)); },
        get(name) { return handlers.has(name) ? event => handlers.get(name).forEach(h => h(event)) : undefined; },
        fire(name, event) { this.get(name)?.(event); }
    };
}
const fields = { q: 'filter-q', status: 'filter-status', sort: 'sort-input', dir: 'dir-input', group: 'filter-group' };
function library(href) {
    const location = new URL(href);
    const replaced = [], pushed = [];
    location.replace = url => replaced.push(url);
    location.reload = () => {};
    const page = events(), documentEvents = events(), nodes = new Map();
    function anchor(path) {
        let href = new URL(path, location).href;
        return { get href() { return href; }, set href(value) { href = new URL(value, location).href; } };
    }
    const tabs = ['installed', 'requests', 'staged'].map(tab => anchor(`/quma/mods?tab=${tab}`));
    const groups = [Object.assign(anchor('/quma/mods?tab=installed&group=edit'), { dataset: { libraryGroup: 'edit' } })];
    const document = Object.assign(documentEvents, {
        getElementById: id => nodes.get(id),
        querySelectorAll: selector => selector === '.library-tabs a' ? tabs : groups
    });
    function node(id, extra = {}) {
        const item = Object.assign(events(), { id, isConnected: true, value: '',
            contains: active => active?.parentId === id,
            matches(selector) { return selector === '[data-review-confirm]' && !!this.confirm; },
            closest(selector) { return selector === '[data-review-scope]' ? this.section : null; },
            focus() { document.activeElement = this; }, blur() { document.activeElement = document.body; }
        }, extra);
        nodes.set(id, item);
        return item;
    }
    document.body = node('body'); document.documentElement = node('html'); document.activeElement = document.body;
    for (const [name, id] of Object.entries(fields)) node(id, { value: location.searchParams.get(name) || ({status:'all',sort:'name',dir:'asc'}[name] || '') });
    node('mod-list-table'); node('staged-review'); node('staged-heading'); node('review-refresh-notice');
    vm.runInNewContext(fs.readFileSync('src/assets/mod-library.js', 'utf8'), {
        URL, location, window: page, document,
        history: { pushState: (_state, _title, url) => { pushed.push(url); location.href = new URL(url, location).href; } }
    });
    function begin(values, background = false) {
        if (!background) {
            for (const [name, value] of Object.entries(values)) nodes.get(fields[name]).value = value;
            documentEvents.fire('input', { target: nodes.get('filter-q') });
        }
        const parameters = Object.fromEntries(Object.entries(fields).map(([name,id]) => [name,nodes.get(id).value]));
        const detail = { xhr: {}, elt: nodes.get(background ? 'mod-list-table' : 'filter-q'), target: nodes.get('mod-list-table'),
            requestConfig: { path: '/quma/api/mods/list', parameters } };
        const event = { detail, preventDefault() { this.defaultPrevented = true; } };
        documentEvents.fire('htmx:beforeRequest', event);
        return event;
    }
    function finish(event) {
        const detail = event.detail;
        const load = { detail, preventDefault() { this.defaultPrevented = true; } };
        detail.elt.fire('htmx:beforeOnLoad', load);
        if (!load.defaultPrevented) {
            const swap = { detail: { ...detail, shouldSwap: true }, preventDefault() { this.defaultPrevented = true; } };
            documentEvents.fire('htmx:beforeSwap', swap);
            if (!swap.defaultPrevented) {
                for (const key of ['sort', 'dir']) nodes.get(fields[key]).value = detail.requestConfig.parameters[key];
                documentEvents.fire('htmx:afterSwap', { detail });
            }
        }
        const done = { detail: { ...detail, successful: true } };
        detail.elt.fire('htmx:afterRequest', done);
        documentEvents.fire('htmx:afterRequest', done);
        return !load.defaultPrevented;
    }
    return { location, replaced, pushed, page, documentEvents, document, tabs, groups, node, nodes, begin, finish };
}

test('old fragments normalize on load and same-document navigation, preserving queries', () => {
    for (const [fragment, tab] of [['queue', 'staged'], ['requests', 'requests'], ['groups', 'installed']]) {
        const initial = library(`http://fixture/quma/mods?q=A%26B&sort=version#${fragment}`);
        assert.equal(initial.replaced.length, 1);
        const direct = new URL(initial.replaced[0], 'http://fixture');
        assert.equal(direct.searchParams.get('q'), 'A&B');
        assert.equal(direct.searchParams.get('tab'), tab);
        assert.equal(direct.hash, '');
        const samePage = library('http://fixture/quma/mods?q=A%26B&sort=version');
        samePage.location.hash = fragment;
        assert.equal(typeof samePage.page.get('hashchange'), 'function');
        samePage.page.get('hashchange')();
        assert.deepEqual(samePage.replaced, initial.replaced);
    }
    assert.equal(library('http://fixture/quma/mods#unrelated').replaced.length, 0);
});

test('successful enhanced filtering updates native group and tab links; SSE does not add history', () => {
    const app = library('http://fixture/quma/mods');
    const request = app.begin({ q: 'changed', status: 'enabled', sort: 'version', dir: 'desc', group: 'optional' });
    app.finish(request);
    assert.equal(app.pushed.length, 1);
    const edit = new URL(app.groups[0].href, 'http://fixture');
    assert.equal(edit.searchParams.get('q'), 'changed');
    assert.equal(edit.searchParams.get('sort'), 'version');
    assert.equal(edit.searchParams.get('dir'), 'desc');
    assert.equal(edit.searchParams.get('group'), 'edit');
    for (const link of app.tabs) assert.equal(new URL(link.href, 'http://fixture').searchParams.get('group'), 'optional');
    app.finish(app.begin({}, true));
    assert.equal(app.pushed.length, 1);
});

for (const scenario of ['search/status', 'sort/group', 'SSE/filter']) {
    test(`superseded ${scenario} response is rejected before OOB or history effects`, () => {
        const app = library('http://fixture/quma/mods');
        const first = app.begin(scenario === 'sort/group' ? { sort: 'version', dir: 'desc' } : { q: 'a' }, scenario === 'SSE/filter');
        const second = app.begin(scenario === 'search/status' ? { status: 'disabled' }
            : scenario === 'sort/group' ? { group: 'optional' } : { q: 'Beta' });
        assert.equal(app.finish(second), true);
        const url = app.location.href, history = app.pushed.length;
        const sort = app.nodes.get('sort-input').value, dir = app.nodes.get('dir-input').value;
        assert.equal(app.finish(first), false);
        assert.equal(app.location.href, url);
        assert.equal(app.pushed.length, history);
        assert.equal(app.nodes.get('sort-input').value, sort);
        assert.equal(app.nodes.get('dir-input').value, dir);
        assert.equal(app.finish(app.begin({}, true)), true, 'current SSE is still allowed');
        assert.equal(app.pushed.length, history);
    });
}

test('input intent invalidates responses during debounce and suppresses racing SSE', () => {
    const app = library('http://fixture/quma/mods');
    const old = app.begin({ q: 'old' });
    app.nodes.get('filter-q').value = 'new';
    app.documentEvents.fire('input', { target: app.nodes.get('filter-q') });
    assert.equal(app.finish(old), false);
    assert.equal(app.begin({}, true).defaultPrevented, true);
    assert.equal(app.finish(app.begin({ q: 'new' })), true);
    assert.equal(app.finish(app.begin({}, true)), true);
});

for (const change of ['same', 'digest', 'scope', 'missing', 'disabled', 'unstage', 'moved']) {
    test(`review focus preserves scoped consent: ${change}`, () => {
        const app = library('http://fixture/quma/mods?tab=staged');
        const id = change === 'unstage' ? 'unstage-1' : 'apply-protected';
        const section = (scope, digest) => ({ dataset: { reviewScope: scope, reviewDigest: digest } });
        const old = app.node(id, { parentId: 'staged-review', confirm: change !== 'unstage', section: section('protected', 'A') });
        old.focus();
        const xhr = {}, target = app.nodes.get('staged-review');
        app.documentEvents.fire('htmx:beforeSwap', { detail: { xhr, target, shouldSwap: true } });
        old.isConnected = false;
        const replacement = app.node(id, { confirm: change !== 'unstage', disabled: change === 'disabled',
            section: section(change === 'scope' ? 'automatic' : 'protected', change === 'digest' ? 'B' : 'A') });
        if (change === 'missing') app.nodes.delete(id);
        const external = app.node('external');
        app.document.activeElement = change === 'moved' ? external : change === 'missing' ? app.document.body : replacement;
        app.documentEvents.fire('htmx:afterSwap', { detail: { xhr, target } });
        const unchanged = ['same', 'unstage'].includes(change);
        assert.equal(app.document.activeElement.id, change === 'moved' ? 'external' : unchanged ? id : 'staged-heading');
        if (!unchanged && change !== 'moved') assert.match(app.nodes.get('review-refresh-notice').textContent, /Review changed/);
    });
}
