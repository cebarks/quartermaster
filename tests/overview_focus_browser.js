// Private-loopback browser regression harness, installed before navigation via --init-script.
// Only the 60s HTMX timers use a manually advanced clock. Poll callbacks still issue real XHRs.
// The optional gate holds one real response's onload callback; it never reads bodies/headers.
(() => {
    const nativeTimeout = window.setTimeout.bind(window);
    const nativeClear = window.clearTimeout.bind(window);
    const minuteTimers = new Map();
    let nextTimer = -1;
    window.setTimeout = (callback, delay, ...args) => {
        if (delay !== 60000) return nativeTimeout(callback, delay, ...args);
        const id = nextTimer--;
        minuteTimers.set(id, () => callback(...args));
        return id;
    };
    window.clearTimeout = id => minuteTimers.delete(id) || nativeClear(id);

    const path = '/quma/api/dashboard/mods';
    const target = () => document.querySelector('[hx-get="' + path + '"]');
    let requests = 0, swaps = 0, sseOpen = false;
    let before, complete, completed, hold = false, held, ready, readyPromise;
    document.addEventListener('htmx:sseOpen', () => { sseOpen = true; });
    document.addEventListener('htmx:beforeRequest', event => {
        if (event.detail.elt === target()) requests++;
    });
    document.addEventListener('htmx:afterSwap', event => {
        if (event.detail.elt !== target()) return;
        swaps++;
        complete?.();
    });
    const open = XMLHttpRequest.prototype.open;
    const send = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url, ...args) {
        this.overviewFocusPath = new URL(url, location.href).pathname;
        return open.call(this, method, url, ...args);
    };
    XMLHttpRequest.prototype.send = function (...args) {
        if (hold && this.overviewFocusPath === path) {
            hold = false;
            const onload = this.onload;
            this.onload = event => {
                held = () => onload.call(this, event);
                ready();
            };
        }
        return send.apply(this, args);
    };
    window.overviewFocusTest = {
        begin(index, gate = false) {
            const links = [...target().querySelectorAll('a')];
            before = {
                link: links[index], index, main: document.querySelector('main'),
                nav: document.querySelector('#signed-in-sidebar'), url: location.href,
                requests, swaps, inside: document.activeElement === links[index]
            };
            if (!before.inside) throw new Error('Focus must start on the selected overview action');
            completed = new Promise(resolve => { complete = resolve; });
            readyPromise = new Promise(resolve => { ready = resolve; });
            hold = gate;
            held = undefined;
            return { inside: before.inside, href: before.link.getAttribute('href'), id: before.link.id, sseOpen };
        },
        advanceMinute() {
            const timers = [...minuteTimers.values()];
            minuteTimers.clear();
            timers.forEach(callback => callback());
            return { advancedMilliseconds: 60000, timerCallbacks: timers.length };
        },
        async responseReady() { await readyPromise; return { held: !!held }; },
        release() { if (!held) throw new Error('No held response'); const callback = held; held = undefined; callback(); },
        async result(outside = false) {
            await completed;
            const links = [...target().querySelectorAll('a')];
            const replacement = links[before.index];
            const expected = outside ? document.querySelector('main .page-heading a[href="/quma/setup"]') : replacement;
            return {
                focused: document.activeElement === expected,
                expectedHref: expected.getAttribute('href'),
                actualHref: document.activeElement.getAttribute('href'),
                activeTag: document.activeElement.tagName,
                insideBefore: before.inside,
                oldLinkRemoved: !before.link.isConnected,
                uniqueIdentity: !!replacement.id && document.querySelectorAll('[id="' + replacement.id + '"]').length === 1,
                identities: links.map(a => ({id: a.id, href: a.getAttribute('href')})),
                mainUnchanged: before.main === document.querySelector('main'),
                sidebarUnchanged: !!before.nav && before.nav === document.querySelector('#signed-in-sidebar'),
                urlUnchanged: before.url === location.href,
                requests: requests - before.requests,
                swaps: swaps - before.swaps,
                sseOpen
            };
        }
    };
})();
