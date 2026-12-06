// Manual browser regression companion for web_requests::workbench_request_role_journey.
// Load with agent-browser eval in the isolated fixture. No tokens or network data.
// arm(id) injects explicitly SYNTHETIC input at the real afterSwap boundary;
// read() asserts after the bundled HTMX's real afterSettle event, without timers.
(function () {
    let armed = null;
    let result = null;
    let linkResult = null;
    function focusedLink() {
        const active = document.activeElement;
        return { tag: active.tagName, owner: active.closest('tbody')?.id || null,
            href: active.tagName === 'A' ? active.getAttribute('href') : null };
    }
    function snapshot(id) {
        const input = document.getElementById('request-reject-comment-' + id);
        const toggle = document.getElementById('request-toggle-' + id);
        const detail = document.getElementById('detail-' + id);
        const active = document.activeElement;
        return {
            value: input.value, start: input.selectionStart, end: input.selectionEnd,
            expanded: toggle.getAttribute('aria-expanded'), visible: detail.checkVisibility(),
            focus: active.id, owner: active.closest('tbody')?.id || null,
            href: active.tagName === 'A' ? active.getAttribute('href') : null
        };
    }
    document.addEventListener('htmx:afterSwap', function (event) {
        const workbench = document.getElementById('request-workbench');
        if (!armed || !workbench || !event.target.contains(workbench)) return;
        const id = armed;
        armed = null;
        const toggle = document.getElementById('request-toggle-' + id);
        if (toggle.getAttribute('aria-expanded') !== 'true') window.toggleRequestDetail(id);
        const input = document.getElementById('request-reject-comment-' + id);
        input.value = 'new replacement draft';
        input.dispatchEvent(new InputEvent('input', { bubbles: true, data: 'new replacement draft' }));
        input.focus();
        input.setSelectionRange(3, 7, 'forward');
        result = { id, driver: 'synthetic afterSwap input, real HTMX settlement', before: snapshot(id) };
    });
    document.addEventListener('htmx:afterSettle', function (event) {
        const workbench = document.getElementById('request-workbench');
        if (!workbench || !event.target.contains(workbench)) return;
        if (linkResult && !linkResult.after) {
            linkResult.after = focusedLink();
            linkResult.passed = linkResult.after.tag === 'A'
                && linkResult.after.owner === linkResult.before.owner
                && linkResult.after.href === linkResult.before.href;
        }
        if (!result || result.after) return;
        result.after = snapshot(result.id);
        const after = result.after;
        result.passed = after.value === 'new replacement draft' && after.start === 3 && after.end === 7
            && after.expanded === 'true' && after.visible
            && after.focus === 'request-reject-comment-' + result.id
            && after.owner === 'request-' + result.id;
    });
    window.qumaN2Probe = {
        arm: function (id) { armed = id; result = null; },
        read: function () {
            if (!result?.after) throw new Error('No real settlement observed yet');
            return result;
        },
        snapshot: snapshot,
        expectSurvivingLink: function (id) {
            const before = focusedLink();
            if (before.tag !== 'A' || before.owner !== 'request-' + id) throw new Error('Focus the actual surviving requester link first');
            linkResult = { before };
        },
        readLink: function () {
            if (!linkResult?.after) throw new Error('No real link settlement observed yet');
            return linkResult;
        }
    };
})();
