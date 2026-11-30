(() => {
    const main = document.querySelector('#content main');
    const sidebar = document.querySelector('#sidebar');
    const current = sidebar?.querySelector('.active');
    if (!main || !sidebar || /\/(print|404)\.html$/.test(location.pathname)) return;

    const home = document.createElement('a');
    home.className = 'reader-brand';
    home.href = sidebar.querySelector('a')?.href || 'index.html';
    home.innerHTML = '<span class="reader-sign" aria-hidden="true"><i></i><i></i><i></i></span>Agent Code <small>Docs</small>';
    sidebar.prepend(home);

    const title = current?.textContent.trim();
    if (!main.querySelector('h1') && title) {
        const heading = document.createElement('h1');
        heading.textContent = title;
        main.prepend(heading);
    }
    const menuTitle = document.querySelector('.menu-title');
    if (menuTitle && title) menuTitle.textContent = title;
    if (current) current.setAttribute('aria-current', 'page');

    const headings = [...main.querySelectorAll('h2[id]')];
    if (headings.length < 2) return;
    const outline = document.createElement('nav');
    outline.className = 'reader-outline';
    outline.setAttribute('aria-label', 'On this page');
    const label = document.createElement('strong');
    label.textContent = 'On this page';
    outline.append(label);
    for (const heading of headings) {
        const link = document.createElement('a');
        link.href = '#' + heading.id;
        link.textContent = heading.textContent;
        outline.append(link);
    }
    main.after(outline);
})();
