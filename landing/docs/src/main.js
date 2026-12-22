// LiteBin Docs — moving between guides, and the Scalar API viewer.
//
// Each guide is a page of its own, built with its content already in the HTML
// (see build.mjs). This script keeps navigation between guides in the browser —
// the next guide is rendered into the page and only the address changes — and
// still serves the addresses guides had before that (/docs/#guide), replacing
// them in the address bar with the guide's own.
import { DOC_MAP, INDEX_META, SITE_ORIGIN, DOCS_PATH, docPath, isGuide, renderMarkdown, guideMeta } from './render.js';

const SCALAR_SRC = 'https://cdn.jsdelivr.net/npm/@scalar/api-reference';
const LOADING = '<div class="flex items-center gap-3 text-zinc-500"><div class="animate-spin h-5 w-5 border-2 border-violet-500/30 border-t-violet-500 rounded-full"></div>Loading...</div>';

const apiView = document.getElementById('view-api');
const docsView = document.getElementById('view-docs');
const content = document.getElementById('doc-content');
const fetched = new Map(); // guide → HTML, for the rest of the visit
let visit = 0; // counts navigations, so a slow fetch cannot overwrite a later one
let scalarApp = null;
let scalarLoading = null;

// The API reference is loaded on first use: a guide's page has no need for it.
function initScalar() {
  if (scalarApp || scalarLoading) return;
  scalarLoading = new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = SCALAR_SRC;
    script.onload = resolve;
    script.onerror = reject;
    document.head.append(script);
  });
  scalarLoading.then(
    () => {
      scalarApp = Scalar.createApiReference('#scalar-app', {
        url: '/docs/openapi.json',
        theme: 'purple',
        // Always dark, whatever the visitor's system setting or earlier choice — which also takes the light/dark switch away
        forceDarkModeState: 'dark',
        layout: 'modern',
        showDeveloperTools: 'never',
        hiddenClients: true,
        hideTestRequestButton: true,
        customCss: `.scalar-app { --scalar-color-1: #7c3aed; --scalar-background: #030308; --scalar-sidebar-background: #030308; }`,
      });
    },
    () => {
      document.getElementById('scalar-app').textContent = 'The API reference could not be loaded. Check your connection and reload the page.';
      scalarLoading = null;
    },
  );
}

// What an address points to: a guide's own page, or the start page — the API
// reference, unless its hash names a guide. Null for anything else.
function parseAddress(url) {
  const match = url.pathname.match(/^\/docs(?:\/([^/]+))?\/?$/);
  if (!match) return null;
  if (match[1]) {
    const key = decodeURIComponent(match[1]);
    return isGuide(key) ? { key, anchor: url.hash.slice(1) } : null;
  }
  const [name, anchor] = url.hash.slice(1).split('/');
  return isGuide(name) ? { key: name, anchor } : { key: 'api' };
}

// Show a route and make it the address. `mode` is 'push' for a navigation the
// reader asked for, and 'replace' when the address is already the one to show
// (on load, on back and forward).
function go(route, mode = 'push') {
  if (!route) return;
  const set = (path, hash) => history[mode === 'push' ? 'pushState' : 'replaceState'](null, '', path + (hash ? `#${hash}` : ''));
  document.getElementById('sidebar').classList.remove('mobile-open');

  if (route.key === 'api') {
    set(DOCS_PATH, 'api');
    setView('api');
    describe(INDEX_META);
    initScalar();
    return;
  }

  set(docPath(route.key), route.anchor);
  setView(route.key);
  const ticket = ++visit;
  // A guide still on the page from before (the API reference was shown since
  // it was put there) is left as it is; the page only describes itself again
  const ready = content.dataset.doc === route.key ? describe(guideMeta(route.key, content.innerHTML)) : renderGuide(route.key, ticket);
  return Promise.resolve(ready)
    .then(() => { if (ticket === visit) jump(route.anchor); })
    .catch((e) => {
      if (ticket === visit) content.innerHTML = `<p class="text-red-400">Failed to load document: ${e.message}</p>`;
    });
}

function setView(name) {
  const api = name === 'api';
  apiView.classList.toggle('hidden', !api);
  docsView.classList.toggle('hidden', api);
  document.querySelectorAll('#sidebar .nav-item').forEach((el) => {
    el.classList.toggle('active', el.dataset.nav === name);
  });
}

// Put a guide on screen: fetched unless it is already in this visit.
async function renderGuide(key, ticket) {
  let html = fetched.get(key);
  if (!html) {
    content.innerHTML = LOADING;
    const resp = await fetch(DOC_MAP[key], { cache: 'no-cache' });
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    // A missing file can come back as the site's index page (200, HTML) — reject it
    const type = resp.headers.get('content-type') || '';
    const md = await resp.text();
    if (type.includes('text/html') || !md.trim() || md.trimStart().startsWith('<!')) throw new Error(`Document not found: ${DOC_MAP[key]}`);
    if (ticket !== visit) return;
    html = renderMarkdown(md, key);
    fetched.set(key, html);
  }
  content.innerHTML = html;
  content.dataset.doc = key;
  describe(guideMeta(key, html));
}

// Make the page describe what is on screen, as the head of that guide's own page does.
function describe({ title, description, path }) {
  const head = document.head;
  const url = SITE_ORIGIN + path;
  document.title = title;
  head.querySelector('link[rel="canonical"]')?.setAttribute('href', url);
  head.querySelector('meta[property="og:url"]')?.setAttribute('content', url);
  head.querySelector('meta[property="og:title"]')?.setAttribute('content', title);
  for (const el of head.querySelectorAll('meta[name="description"], meta[property="og:description"]')) {
    el.setAttribute('content', description);
  }
}

// To the heading the address names, otherwise to the top of the page. Never
// animated: this runs on every page change.
function jump(anchor) {
  const target = anchor && document.getElementById(anchor);
  if (target) target.scrollIntoView({ block: 'start' });
  else window.scrollTo(0, 0);
}

// A link to another docs page is followed here, so the page does not reload.
document.addEventListener('click', (e) => {
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  const link = e.target.closest('a[href]');
  if (!link || link.target === '_blank' || link.hasAttribute('download')) return;
  const url = new URL(link.href, location.href);
  // The same page is a jump to a heading, which the browser does itself
  if (url.origin !== location.origin || url.pathname === location.pathname) return;
  const route = parseAddress(url);
  if (!route) return;
  e.preventDefault();
  go(route);
});

window.addEventListener('popstate', followHistory);
window.addEventListener('hashchange', followHistory);

// Back, forward, and a changed hash. The API reference keeps a history of its
// own inside its view (addresses like #api/tag/…); that is left to it.
function followHistory() {
  const route = parseAddress(location);
  if (route?.key === 'api' && !apiView.classList.contains('hidden')) return;
  go(route, 'replace');
}

// Mobile sidebar toggle
document.getElementById('sidebar-toggle').addEventListener('click', () => {
  document.getElementById('sidebar').classList.toggle('mobile-open');
});

// Boot. A guide's own page arrives with the guide already in it. The start page
// shows the API reference — unless its hash names a guide, the form guides had
// before each got a page, in which case that guide is shown from its address.
const start = parseAddress(location);
if (start?.key === 'api') {
  initScalar();
} else if (start && content.dataset.doc !== start.key) {
  go(start, 'replace');
}
