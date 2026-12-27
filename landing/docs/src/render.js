// Rendering a guide to HTML and deciding where its links go. No browser here:
// the docs page (src/main.js) and the site build (build.mjs) both use this file.

// Each guide and where its markdown is served from. `api` is the Scalar API
// reference view on the docs start page, not a markdown page; `agents` is the
// landing page that docs/topics/agents.md links to.
export const DOC_MAP = {
  'api': null,
  'agents': '/agents',
  'cli-reference': '/docs/guides/cli-reference.md',
  'ship': '/docs/guides/ship.md',
  'multi-service': '/docs/guides/multi-service.md',
  'multi-server': '/docs/guides/multi-server.md',
  'domains': '/docs/guides/domains.md',
  'import-containers': '/docs/guides/import-containers.md',
  'volumes': '/docs/guides/volumes.md',
  'registries': '/docs/guides/registries.md',
  'image-layers': '/docs/guides/image-layers.md',
  'env-secrets': '/docs/guides/env-secrets.md',
  'configuration': '/docs/guides/configuration.md',
  'security': '/docs/guides/security.md',
  'installing-external-apps': '/docs/guides/installing-external-apps.md',
  'capabilities': '/docs/guides/capabilities.md',
  'faq': '/docs/guides/faq.md',
  'backup': '/docs/guides/backup.md',
  'project-backup': '/docs/guides/project-backup.md',
  'demo-mode': '/docs/guides/demo-mode.md',
  'github-connect': '/docs/guides/github-connect.md',
  'ai-native': '/docs/guides/ai-native.md',
  'architecture': '/docs/guides/architecture.md',
  'decisions': '/docs/guides/decisions.md',
  'failure-model': '/docs/guides/failure-model.md',
  'resource-protection': '/docs/guides/resource-protection.md',
  'scale-to-zero': '/docs/guides/scale-to-zero.md',
  'user-flows': '/docs/guides/user-flows.md',
};

// Docs without a page of their own that have an equivalent on the site: a link
// to the doc opens that page instead of the repository.
export const DOC_ALIAS = {
  'api-reference': 'api', // the Scalar API view
  cli: 'cli-reference', // the generated command-line reference
};

// Repository base and the folder each doc lives in, for links that leave the
// site (planning and dev docs, source files). Docs default to docs/topics.
const GITHUB_BASE = 'https://github.com/mtsandeep/l8bin/';
const REPO_DIR = {
  'cli-reference': 'docs/reference',
  architecture: 'docs/architecture',
  decisions: 'docs/architecture',
  'failure-model': 'docs/architecture',
  'resource-protection': 'docs/architecture',
  'scale-to-zero': 'docs/architecture',
  'user-flows': 'docs/architecture',
};

// Addresses: the docs start page (/docs, the API reference) and, under it, a
// page per guide. No address ends in a slash, except the home page. The origin
// is what canonical links and the sitemap use.
export const SITE_ORIGIN = 'https://l8bin.com';
export const DOCS_PATH = '/docs';
export const docPath = (key) => `${DOCS_PATH}/${key}`;
export const isGuide = (key) => DOC_MAP[key]?.endsWith('.md');

// Reverse lookup: filename → DOC_MAP key (for rewriting .md links to site pages)
const DOC_KEY_BY_FILE = Object.fromEntries(
  Object.entries(DOC_MAP)
    .filter(([, url]) => url?.endsWith('.md'))
    .map(([key, url]) => [url.split('/').pop(), key])
);

// Where a markdown link written in doc `docKey` goes:
//   #anchor                       → the same page, scrolled to that heading
//   name.md or ../folder/name.md  → a published doc, or one with an equivalent page
//                                    (matched by filename, however the path is
//                                    written) → that guide's page
//   any other relative path       → that file in the repository, on GitHub
// Absolute URLs are returned unchanged.
export function resolveDocLink(href, docKey) {
  if (/^[a-z][a-z0-9+.-]*:/i.test(href)) return href;
  if (href.startsWith('#')) return `${docPath(docKey)}#${href.slice(1)}`;
  const [path, anchor] = href.split('#');
  const name = path.slice(path.lastIndexOf('/') + 1).replace(/\.md$/, '');
  const key = path.endsWith('.md')
    ? (DOC_KEY_BY_FILE[`${name}.md`] ?? (Object.hasOwn(DOC_MAP, name) ? name : DOC_ALIAS[name]))
    : undefined;
  if (key && Object.hasOwn(DOC_MAP, key)) {
    const url = DOC_MAP[key];
    if (!url) return `${DOCS_PATH}#api`; // a view rather than a markdown page
    return url.endsWith('.md') ? (anchor ? `${docPath(key)}#${anchor}` : docPath(key)) : url;
  }
  const kind = path.endsWith('/') ? 'tree' : 'blob';
  const repoPath = normalizePath(`${REPO_DIR[docKey] || 'docs/topics'}/${path}`);
  return `${GITHUB_BASE}${kind}/main/${repoPath}${anchor ? `#${anchor}` : ''}`;
}

// Collapse '.' and '..' segments in a slash-separated path.
export function normalizePath(path) {
  const out = [];
  for (const part of path.split('/')) {
    if (part === '..') out.pop();
    else if (part && part !== '.') out.push(part);
  }
  return out.join('/');
}

// Simple markdown → HTML (no dependency, covers common patterns).
// `docKey` is the DOC_MAP key of the doc, used to resolve its links.
export function renderMarkdown(md, docKey) {
  // Extract fenced code blocks first so later replacements (especially the
  // paragraph wrap) can't mangle their contents. Placeholders look like HTML
  // tags so the paragraph regex skips them.
  const codeBlocks = [];
  // A byte-order mark (a file written through a Windows shell) would keep the
  // first line from being read as a heading.
  let html = md.replace(/^\uFEFF/, '').replace(/\r\n/g, '\n')
    .replace(/```(\w*)\n([\s\S]*?)```/g, (_, lang, code) => {
      const escaped = escapeHtml(code.trimEnd());
      codeBlocks.push(`<pre class="code-block"><code class="lang-${lang || 'text'}">${escaped}</code></pre>`);
      return `<div data-cb="${codeBlocks.length - 1}"></div>`;
    });

  html = html
    // GFM tables: header row | separator | body rows
    .replace(/(^\|[^\n]+\|\s*\n\|[\s|:-]+\|\s*\n(?:\|[^\n]+\|\s*\n?)+)/gm, (block) => {
      const lines = block.trim().split('\n');
      const splitRow = (line) =>
        line.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map(c => c.trim());
      const header = splitRow(lines[0]);
      const rows = lines.slice(2).map(splitRow);
      let out = '<table class="md-table"><thead><tr>' +
        header.map(h => `<th>${h}</th>`).join('') +
        '</tr></thead><tbody>';
      for (const row of rows) out += '<tr>' + row.map(c => `<td>${c}</td>`).join('') + '</tr>';
      out += '</tbody></table>';
      return out + '\n';
    })
    // Inline code (escaped, like fenced blocks: a placeholder such as <url>
    // must show as text, not parse as a tag). Asterisks are parked so the
    // emphasis rules below cannot pair with a glob such as `*.yml`.
    .replace(/`([^`]+)`/g, (_, code) => `<code class="inline-code">${escapeHtml(code).replace(/\*/g, '\u0001')}</code>`)
    // Headers (with slug IDs for anchor navigation). h5/h6 are repeating
    // section labels (e.g. clap-markdown's "Options:" / "Arguments:"), so they
    // get a label class and no ID — slugs would collide across commands.
    .replace(/^###### (.+)$/gm, (_, t) => `<h6 class="md-label">${t.replace(/\*\*/g, '')}</h6>`)
    .replace(/^##### (.+)$/gm, (_, t) => `<h5 class="md-label">${t.replace(/\*\*/g, '')}</h5>`)
    .replace(/^#### (.+)$/gm, (_, t) => `<h4 id="${slugify(t)}">${t}</h4>`)
    .replace(/^### (.+)$/gm, (_, t) => `<h3 id="${slugify(t)}">${t}</h3>`)
    .replace(/^## (.+)$/gm, (_, t) => `<h2 id="${slugify(t)}">${t}</h2>`)
    .replace(/^# (.+)$/gm, (_, t) => `<h1 id="${slugify(t)}">${t}</h1>`)
    // Blockquotes
    .replace(/^> (.+)$/gm, '<blockquote>$1</blockquote>')
    // Bold & italic
    .replace(/\*\*\*(.+?)\*\*\*/g, '<strong><em>$1</em></strong>')
    .replace(/\*\*(.+?)\*\*/g, '<strong>$1</strong>')
    .replace(/\*(.+?)\*/g, '<em>$1</em>')
    // Give inline code its asterisks back
    .replace(/\u0001/g, '*')
    // Links: links inside the site open in the page; everything else (the
    // repository on GitHub, other sites) opens in a new tab
    .replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, text, href) => {
      const target = resolveDocLink(href, docKey);
      return /^[a-z][a-z0-9+.-]*:/i.test(target)
        ? `<a href="${target}" target="_blank" rel="noopener">${text}</a>`
        : `<a href="${target}">${text}</a>`;
    })
    // Unordered lists
    .replace(/^[-*] (.+)$/gm, '<li class="ul-item">$1</li>')
    // Ordered lists. The number is kept when the list does not start at 1, so a
    // list that resumes after a code block or paragraph keeps counting.
    .replace(/^(\d+)\. (.+)$/gm, (_, n, text) => `<li class="ol-item"${n === '1' ? '' : ` data-start="${n}"`}>${text}</li>`)
    // Horizontal rules
    .replace(/^---$/gm, '<hr />');

  // An item that wraps onto the next line: an indented line that is not an item
  // itself is the rest of the item above it. (An indented item is not nested
  // here — lists are flat — so it stays a paragraph of its own.)
  for (let joined = true; joined;) {
    joined = false;
    html = html.replace(/(<li class="(?:ul|ol)-item"(?: data-start="\d+")?>[^\n]*)<\/li>\n[ \t]+(?!\s|\d+\. |[-*] )(.+)/g, (_, item, rest) => {
      joined = true;
      return `${item} ${rest}</li>`;
    });
  }

  // Paragraphs: lines not already wrapped in a block element. A line that
  // begins with inline markup (<code>, <strong>, <em>, a link) is a paragraph too.
  html = html.replace(/^(?!<\/?(?!(?:code|a|strong|em)\b)[a-z])(.+)$/gm, '<p>$1</p>');

  // Wrap consecutive <li class="ul-item"> in <ul>, and <li class="ol-item"> in <ol>
  html = html.replace(/((?:<li class="ul-item">[\s\S]*?<\/li>\s*)+)/g, '<ul>$1</ul>');
  html = html.replace(/((?:<li class="ol-item"(?: data-start="\d+")?>[\s\S]*?<\/li>\s*)+)/g, (group) => {
    const start = group.match(/^<li class="ol-item" data-start="(\d+)"/);
    return `<ol${start ? ` start="${start[1]}"` : ''}>${group.replace(/ data-start="\d+"/g, '')}</ol>`;
  });

  // Restore fenced code blocks
  html = html.replace(/<div data-cb="(\d+)"><\/div>/g, (_, i) => codeBlocks[Number(i)]);

  return html;
}

export function escapeHtml(str) {
  return str.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

// Slugify header text for anchor IDs (matches clap-markdown's anchor convention).
// Inline code is HTML-escaped by the time a heading gets here; ids follow the
// text as written, so the entities are undone first.
export function slugify(text) {
  return text
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&amp;/g, '&')
    .replace(/<[^>]+>/g, '') // strip any inline HTML (e.g. <code>)
    .toLowerCase()
    .replace(/[^\w\s-]/g, '') // drop non-word chars except spaces/hyphens
    .trim()
    .replace(/\s/g, '-');
}

// The docs start page, as the page describes itself in its own head.
export const INDEX_META = {
  title: 'Docs - LiteBin',
  description: 'LiteBin API reference and documentation.',
  path: DOCS_PATH,
};

// What a guide's page says about itself: its title is its first heading, and its
// description the opening sentences of its first paragraph.
export function guideMeta(key, html) {
  const heading = html.match(/<h1[^>]*>([\s\S]*?)<\/h1>/);
  const name = heading ? plainText(heading[1]) : key;
  return { title: `${name} - LiteBin Docs`, description: openingSentences(html) || `LiteBin docs: ${name}.`, path: docPath(key) };
}

function plainText(html) {
  return html
    .replace(/<[^>]+>/g, ' ')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&amp;/g, '&')
    .replace(/\s+/g, ' ')
    // markup removed next to punctuation leaves a gap: "Litestream ." — but not
    // before a name that starts with a dot: "in .env"
    .replace(/\s+([.,;:!?)](?=\s|$))/g, '$1')
    .replace(/\(\s+/g, '(')
    .trim();
}

// The guide's opening sentences, for its description: as many whole sentences
// of its first run of prose as fit in 200 characters. The run starts at the
// guide's first paragraph and ends at the first list, table, code block or
// such. An indented paragraph continues a list item, so it is never the start.
// A run with no complete sentence (a lead-in ending in a colon) counts for
// nothing, and the caller falls back to a plain description.
function openingSentences(html) {
  const paragraphs = [];
  for (const block of html.trim().split(/\n\s*\n/)) {
    if (/^<p>\S/.test(block)) paragraphs.push(plainText(block));
    else if (paragraphs.length || !/^<h[1-6][ >]/.test(block)) break;
    if (paragraphs.join(' ').length >= 200) break;
  }
  const text = paragraphs.join(' ');
  // A sentence ends at a period (not a decimal) followed by a new sentence.
  const ends = [...text.matchAll(/[.!?](?=\s+[A-Z0-9"'`(]|$)/g)].map((m) => m.index + 1);
  if (!ends.length) return '';
  const fitting = ends.filter((end) => end <= 200);
  // One sentence longer than 200 characters is cut
  return fitting.length ? text.slice(0, fitting[fitting.length - 1]) : `${text.slice(0, 160).replace(/\s+\S*$/, '')}…`;
}
