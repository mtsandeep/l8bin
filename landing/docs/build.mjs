// One page per guide, built from the docs page. A guide then has an address of
// its own (/docs/<name>) with its content already in the HTML — which is what
// search engines read — while moving between guides stays in the browser
// (src/main.js). The sitemap is written in the same step, so it lists the pages
// that exist.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { SITE_ORIGIN, DOCS_PATH, DOC_MAP, docPath, escapeHtml, renderMarkdown, guideMeta } from './src/render.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const guides = Object.keys(DOC_MAP).filter((key) => DOC_MAP[key]?.endsWith('.md'));
// Pages written by hand; the guides' pages are added to these. None ends in a
// slash except the home page: docs and live are folders on disk, but nginx
// serves each at the plain address and redirects the slash form to it.
const PAGES = ['/', '/quickstart', '/agents', '/live', DOCS_PATH];
// The folder pages, by address. `vite` only serves them with the slash, so the
// dev server answers without it the way nginx does.
const FOLDER_PAGES = { [DOCS_PATH]: 'docs', '/live': 'live' };

// A guide's page: the docs page with the guide in its article, describing itself.
export function guidePage(template, root, key) {
  const source = path.join(root, 'public', DOC_MAP[key]);
  if (!fs.existsSync(source)) {
    throw new Error(`${path.relative(root, source)} is missing. Guides are copied there from docs/ before a build — the "Copy docs into landing" step in .github/workflows/deploy-landing.yml lists them.`);
  }
  const html = renderMarkdown(fs.readFileSync(source, 'utf8'), key);
  const meta = guideMeta(key, html);
  const attr = (value) => escapeHtml(value).replace(/"/g, '&quot;');

  let page = template;
  page = replaceOnce(page, /<title>[^<]*<\/title>/, `<title>${escapeHtml(meta.title)}</title>`, 'title');
  page = replaceOnce(page, /<meta name="description" content="[^"]*"\s*\/?>/, `<meta name="description" content="${attr(meta.description)}" />`, 'description');
  page = replaceOnce(page, /<link rel="canonical" href="[^"]*"\s*\/?>/, `<link rel="canonical" href="${SITE_ORIGIN}${meta.path}" />`, 'canonical link');
  page = replaceOnce(page, /<meta property="og:title" content="[^"]*"\s*\/?>/, `<meta property="og:title" content="${attr(meta.title)}" />`, 'og:title');
  page = replaceOnce(page, /<meta property="og:description" content="[^"]*"\s*\/?>/, `<meta property="og:description" content="${attr(meta.description)}" />`, 'og:description');
  page = replaceOnce(page, /<meta property="og:url" content="[^"]*"\s*\/?>/, `<meta property="og:url" content="${SITE_ORIGIN}${meta.path}" />`, 'og:url');
  page = replaceOnce(page, /<article id="doc-content" class="prose-docs"><\/article>/, `<article id="doc-content" class="prose-docs" data-doc="${key}">${html}</article>`, 'empty article');
  // The guide is what the page shows; the API reference view is hidden until asked for
  page = replaceOnce(page, /<div id="view-api" class="([^"]*)"/, (_, cls) => `<div id="view-api" class="${cls.replace(/\bhidden\b/, '').trim()} hidden"`, 'API view');
  page = replaceOnce(page, /<div id="view-docs" class="([^"]*)"/, (_, cls) => `<div id="view-docs" class="${cls.replace(/\bhidden\b/, '').trim()}"`, 'docs view');
  // The sidebar marks this guide, and only this guide, as the one on screen
  page = page.replace(/<a ([^>]*\bdata-nav="([^"]+)"[^>]*)>/g, (_, attrs, name) => {
    const active = name === key ? ' class="nav-item active"' : ' class="nav-item"';
    return `<a ${attrs.replace(/ class="nav-item( active)?"/, active)}>`;
  });
  const marked = [...page.matchAll(/<a [^>]*\bdata-nav="([^"]+)"[^>]*class="nav-item active">/g)].map((m) => m[1]);
  if (marked.length !== 1 || marked[0] !== key) {
    throw new Error(`docs page: expected the sidebar to mark "${key}" as on screen, found [${marked.join(', ')}]`);
  }
  return page;
}

// Replace the one place `pattern` matches; anything else means the docs page
// changed shape and this file has to follow.
function replaceOnce(html, pattern, replacement, what) {
  const found = [...html.matchAll(new RegExp(pattern.source, pattern.flags.includes('g') ? pattern.flags : `${pattern.flags}g`))];
  if (found.length !== 1) throw new Error(`docs page: expected exactly one ${what}, found ${found.length}`);
  return html.replace(pattern, replacement);
}

function sitemap() {
  const urls = [...PAGES, ...guides.map(docPath)];
  return [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">',
    ...urls.map((url) => `  <url>\n    <loc>${SITE_ORIGIN}${url}</loc>\n  </url>`),
    '</urlset>',
    '',
  ].join('\n');
}

export default function docsPages() {
  let config;
  return {
    name: 'docs-pages',
    configResolved(resolved) {
      config = resolved;
    },
    // `vite`: a guide's address serves what the build will write, and the
    // folder pages answer at their address without the slash
    configureServer(server) {
      server.middlewares.use(async (req, res, next) => {
        const pathname = req.url.split('?')[0];
        try {
          const folder = FOLDER_PAGES[pathname];
          if (folder) {
            const page = fs.readFileSync(path.join(server.config.root, folder, 'index.html'), 'utf8');
            res.setHeader('Content-Type', 'text/html');
            res.end(await server.transformIndexHtml(req.url, page));
            return;
          }
          const key = decodeURIComponent((pathname.match(/^\/docs\/([^/]+)$/) || [])[1] || '');
          if (!guides.includes(key)) return next();
          const page = guidePage(fs.readFileSync(path.join(here, 'index.html'), 'utf8'), server.config.root, key);
          res.setHeader('Content-Type', 'text/html');
          res.end(await server.transformIndexHtml(req.url, page));
        } catch (err) {
          next(err);
        }
      });
    },
    closeBundle() {
      const out = path.resolve(config.root, config.build.outDir);
      const index = path.join(out, 'docs', 'index.html');
      if (!fs.existsSync(index)) return;
      const template = fs.readFileSync(index, 'utf8');
      for (const key of guides) {
        fs.writeFileSync(path.join(out, 'docs', `${key}.html`), guidePage(template, config.root, key));
      }
      fs.writeFileSync(path.join(out, 'sitemap.xml'), sitemap());
    },
  };
}
