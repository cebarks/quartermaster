(() => {
    const check = (condition, message) => { if (!condition) throw new Error(message); };
    const result = {
        path: location.pathname,
        width: innerWidth,
        overflow: document.documentElement.scrollWidth > innerWidth,
        localNavigation: document.querySelector('.section-navigation')?.getAttribute('aria-label'),
        sidebars: document.querySelectorAll('#signed-in-sidebar').length
    };
    check(result.sidebars === 1, 'Expected one signed-in shell');
    if (matchMedia('(prefers-reduced-motion: reduce)').matches) {
        result.sidebarTransition = getComputedStyle(document.querySelector('.signed-in-sidebar')).transitionDuration;
        check(result.sidebarTransition === '0s', 'Sidebar transition ignores reduced motion');
        const log = document.querySelector('.log-container');
        if (log) {
            result.logScroll = getComputedStyle(log).scrollBehavior;
            check(result.logScroll === 'auto', 'Log scrolling ignores reduced motion');
        }
    }
    if (location.pathname === '/quma/logs') {
        result.serverSelected = document.querySelector('.tab.active')?.dataset.tab === 'server';
        result.appLoaded = !document.querySelector('#app-log-container').textContent.includes('Loading...');
        result.privateFailureVisible = document.querySelector('#server-log-container').textContent.includes('Task 8 private fixture: container service unavailable');
        check(result.serverSelected, 'Server deep link did not restore its tab');
        check(result.appLoaded, 'Initial log load never completed');
        check(result.privateFailureVisible, 'Private unavailable-service response was not rendered');
    }
    if (location.pathname === '/quma/admin') {
        result.rows = document.querySelectorAll('#admin-content tbody tr').length;
        result.keyboardScrollRegion = document.getElementById('admin-content').getAttribute('tabindex') === '0';
        check(result.rows >= 5, 'Expected populated user table');
        check(result.keyboardScrollRegion, 'User table needs a keyboard-accessible scroll region');
    }
    check(!result.overflow, 'Management content overflows the viewport');
    return result;
})()
