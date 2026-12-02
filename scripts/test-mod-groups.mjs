// Run with: node --test scripts/test-mod-groups.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const template = readFileSync(new URL('../templates/mods/partials/groups.html', import.meta.url), 'utf8');
const script = template.match(/<script>([\s\S]*?)<\/script>/)[1];

function setup({ hash = '#groups', response, error, jsonError } = {}) {
    let click;
    const navigations = [];
    const alerts = [];
    const button = {
        disabled: false,
        textContent: 'Save Groups',
        addEventListener: (_, handler) => { click = handler; },
    };
    const form = { querySelectorAll: () => [], addEventListener: () => {} };
    let href = 'https://quma.example/quma/mods' + hash;
    const location = {
        get href() { return href; },
        set href(value) { navigations.push(value); href = value; },
        reload() { navigations.push('reload'); },
    };
    const requests = [];
    vm.runInNewContext(script, {
        URL,
        window: { location },
        document: {
            body: { addEventListener: () => {} },
            querySelector: () => ({ addEventListener: () => {} }),
            getElementById: id => ({
                'groups-form': form,
                'save-groups-btn': button,
                'groups-csrf': { value: 'csrf-token' },
            })[id],
        },
        fetch: async (url, options) => {
            requests.push({ url, options });
            if (error) throw new Error(error);
            return { json: async () => {
                if (jsonError) throw new Error(jsonError);
                return response ?? { ok: true, redirect: '/quma/mods#groups' };
            } };
        },
        alert: message => alerts.push(message),
    });
    return { button, click, navigations, alerts, requests };
}

// Drain the fetch/json promise chain without timers or arbitrary sleeps.
async function save(app) {
    app.click();
    assert.equal(app.button.disabled, true);
    assert.equal(app.button.textContent, 'Saving...');
    await new Promise(resolve => setImmediate(resolve));
}

test('saving from the groups URL reloads even when the redirect URL is unchanged', async () => {
    const app = setup();
    await save(app);
    assert.deepEqual(app.navigations, ['reload']);
    assert.equal(app.requests[0].url, '/quma/mods/groups');
    assert.equal(app.requests[0].options.method, 'POST');
    assert.deepEqual(JSON.parse(app.requests[0].options.body), {
        csrf_token: 'csrf-token', groups: [],
    });
    assert.deepEqual(app.alerts, []);
});

test('saving from another hash preserves navigation to the groups tab', async () => {
    const app = setup({ hash: '#installed' });
    await save(app);
    assert.deepEqual(app.navigations, ['/quma/mods#groups']);
});

for (const [name, options, message] of [
    ['application error', { response: { ok: false, error: 'Invalid group' } }, 'Invalid group'],
    ['network error', { error: 'Connection closed' }, 'Network error: Connection closed'],
    ['invalid JSON', { jsonError: 'Invalid JSON' }, 'Network error: Invalid JSON'],
]) {
    test(`${name} restores the save button and displays the error`, async () => {
        const app = setup(options);
        await save(app);
        assert.equal(app.button.disabled, false);
        assert.equal(app.button.textContent, 'Save Groups');
        assert.deepEqual(app.alerts, [message]);
        assert.deepEqual(app.navigations, []);
    });
}
