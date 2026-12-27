<script lang="ts">
  import { onMount } from 'svelte';

  interface Props {
    markdown: string;
  }

  let { markdown }: Props = $props();

  type InlineToken =
    | { type: 'text'; value: string }
    | { type: 'code'; value: string }
    | { type: 'bold'; value: string }
    | { type: 'italic'; value: string };

  type Block =
    | { type: 'heading'; level: number; text: string }
    | { type: 'paragraph'; text: string }
    | { type: 'list'; ordered: boolean; items: string[] }
    | { type: 'table'; headers: string[]; rows: string[][] }
    | { type: 'image'; alt: string; src: string }
    | { type: 'mermaid'; code: string; id: string }
    | { type: 'code'; lang: string; code: string };

  let mermaidSvgs = $state<Record<string, string>>({});
  let darkMode = $state(false);

  const SAFE_DATA_IMAGE_RE = /^data:image\/(?:png|jpeg|webp|gif|svg\+xml);base64,[A-Za-z0-9+/=\s]+$/;

  function parseInline(input: string): InlineToken[] {
    const out: InlineToken[] = [];
    const re = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*)/g;
    let last = 0;
    let match: RegExpExecArray | null;
    while ((match = re.exec(input)) !== null) {
      if (match.index > last) {
        out.push({ type: 'text', value: input.slice(last, match.index) });
      }
      const raw = match[0];
      if (raw.startsWith('`')) {
        out.push({ type: 'code', value: raw.slice(1, -1) });
      } else if (raw.startsWith('**')) {
        out.push({ type: 'bold', value: raw.slice(2, -2) });
      } else if (raw.startsWith('*')) {
        out.push({ type: 'italic', value: raw.slice(1, -1) });
      }
      last = match.index + raw.length;
    }
    if (last < input.length) {
      out.push({ type: 'text', value: input.slice(last) });
    }
    return out;
  }

  function splitTableRow(line: string): string[] {
    const trimmed = line.trim().replace(/^\|/, '').replace(/\|$/, '');
    return trimmed.split('|').map((c) => c.trim());
  }

  function isTableSeparator(line: string): boolean {
    const cells = splitTableRow(line);
    return cells.length > 0 && cells.every((c) => /^:?-{3,}:?$/.test(c));
  }

  function parseMarkdown(src: string): Block[] {
    const lines = src.replace(/\r\n/g, '\n').split('\n');
    const blocks: Block[] = [];
    let i = 0;
    let mermaidSeq = 0;

    while (i < lines.length) {
      const line = lines[i];
      const trimmed = line.trim();
      if (!trimmed) {
        i += 1;
        continue;
      }

      // Fenced code / Mermaid block
      const fence = trimmed.match(/^```([\w-]*)\s*$/);
      if (fence) {
        const lang = (fence[1] || '').toLowerCase();
        i += 1;
        const buf: string[] = [];
        while (i < lines.length && !lines[i].trim().startsWith('```')) {
          buf.push(lines[i]);
          i += 1;
        }
        if (i < lines.length) i += 1;
        const code = buf.join('\n').trim();
        if (lang === 'mermaid' && code) {
          mermaidSeq += 1;
          blocks.push({ type: 'mermaid', code, id: `mmd-${mermaidSeq}` });
        } else if (code) {
          blocks.push({ type: 'code', lang, code });
        }
        continue;
      }

      // Standalone safe inline image `![alt](data:image/...)`
      const imgMatch = trimmed.match(/^!\[([^\]]*)\]\(([^)]+)\)$/);
      if (imgMatch && SAFE_DATA_IMAGE_RE.test(imgMatch[2].trim())) {
        blocks.push({
          type: 'image',
          alt: imgMatch[1].trim() || 'Deliverable image',
          src: imgMatch[2].trim(),
        });
        i += 1;
        continue;
      }

      // Heading
      const heading = trimmed.match(/^(#{1,4})\s+(.+)$/);
      if (heading) {
        blocks.push({
          type: 'heading',
          level: heading[1].length,
          text: heading[2].trim(),
        });
        i += 1;
        continue;
      }

      // Markdown table
      if (
        trimmed.includes('|') &&
        i + 1 < lines.length &&
        isTableSeparator(lines[i + 1])
      ) {
        const headers = splitTableRow(line);
        i += 2;
        const rows: string[][] = [];
        while (i < lines.length && lines[i].trim().includes('|') && lines[i].trim() !== '') {
          rows.push(splitTableRow(lines[i]));
          i += 1;
        }
        blocks.push({ type: 'table', headers, rows });
        continue;
      }

      // Bullet / ordered list
      if (/^[-*+]\s+/.test(trimmed) || /^\d+\.\s+/.test(trimmed)) {
        const ordered = /^\d+\.\s+/.test(trimmed);
        const items: string[] = [];
        while (i < lines.length) {
          const cur = lines[i].trim();
          const m = ordered ? cur.match(/^\d+\.\s+(.+)$/) : cur.match(/^[-*+]\s+(.+)$/);
          if (!m) break;
          items.push(m[1].trim());
          i += 1;
        }
        blocks.push({ type: 'list', ordered, items });
        continue;
      }

      // Paragraph
      const para: string[] = [];
      while (i < lines.length) {
        const cur = lines[i].trim();
        if (
          !cur ||
          cur.startsWith('```') ||
          /^#{1,4}\s+/.test(cur) ||
          /^[-*+]\s+/.test(cur) ||
          /^\d+\.\s+/.test(cur) ||
          /^!\[[^\]]*\]\(data:image\//.test(cur) ||
          (cur.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
        ) {
          break;
        }
        para.push(cur);
        i += 1;
      }
      if (para.length > 0) {
        blocks.push({ type: 'paragraph', text: para.join(' ') });
      }
    }

    return blocks;
  }

  const blocks = $derived(parseMarkdown(markdown));

  let mermaidLoader: Promise<any> | null = null;

  function loadMermaid(): Promise<any> {
    if (!mermaidLoader) {
      const url = new URL('./_diagrams/mermaid/mermaid.esm.min.mjs', window.location.href).href;
      mermaidLoader = import(/* @vite-ignore */ url)
        .then((mod) => mod?.default ?? mod)
        .catch(() => null);
    }
    return mermaidLoader;
  }

  function sanitizeSvg(raw: string): string | null {
    if (!raw || raw.length > 2 * 1024 * 1024) return null;
    const parser = new DOMParser();
    const doc = parser.parseFromString(raw, 'image/svg+xml');
    const svg = doc.documentElement;
    if (!svg || svg.localName !== 'svg' || doc.querySelector('parsererror')) {
      return null;
    }
    for (const forbidden of svg.querySelectorAll('script,iframe,object,embed,foreignObject')) {
      forbidden.remove();
    }
    for (const node of [svg, ...svg.querySelectorAll('*')]) {
      for (const attr of [...node.attributes]) {
        if (/^on/i.test(attr.name)) {
          node.removeAttribute(attr.name);
        } else if (/href$/i.test(attr.name) && !attr.value.startsWith('#')) {
          node.removeAttribute(attr.name);
        } else if (/(?:javascript:|https?:|file:|@import)/i.test(attr.value)) {
          node.removeAttribute(attr.name);
        }
      }
    }
    svg.setAttribute('style', 'max-width: 100%; height: auto; display: block;');
    return new XMLSerializer().serializeToString(svg);
  }

  async function renderMermaidBlocks(currentBlocks: Block[], isDark: boolean) {
    const mmdBlocks = currentBlocks.filter(
      (b): b is Extract<Block, { type: 'mermaid' }> => b.type === 'mermaid',
    );
    if (mmdBlocks.length === 0) {
      mermaidSvgs = {};
      return;
    }
    const mermaid = await loadMermaid();
    if (!mermaid || typeof mermaid.render !== 'function') {
      return;
    }
    mermaid.initialize({
      startOnLoad: false,
      securityLevel: 'strict',
      suppressErrorRendering: true,
      theme: isDark ? 'dark' : 'default',
      htmlLabels: false,
      fontFamily: '-apple-system, BlinkMacSystemFont, sans-serif',
      flowchart: { htmlLabels: false, useMaxWidth: true },
    });
    const next: Record<string, string> = {};
    for (const b of mmdBlocks) {
      try {
        const renderId = `${b.id}-${Date.now()}-${Math.floor(Math.random() * 10000)}`;
        const result = await mermaid.render(renderId, b.code);
        const rawSvg = typeof result === 'string' ? result : result?.svg;
        const clean = sanitizeSvg(rawSvg);
        if (clean) {
          next[b.id] = clean;
        }
      } catch {
        // Fall back to monospace code block on syntax error
      }
    }
    mermaidSvgs = next;
  }

  onMount(() => {
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    const sync = () => {
      darkMode = mq.matches;
    };
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  });

  $effect(() => {
    void renderMermaidBlocks(blocks, darkMode);
  });
</script>

<div class="deliverable-body">
  {#each blocks as block}
    {#if block.type === 'heading'}
      <div class={`md-h md-h${block.level}`}>
        {#each parseInline(block.text) as tok}
          {#if tok.type === 'code'}<code>{tok.value}</code>
          {:else if tok.type === 'bold'}<strong>{tok.value}</strong>
          {:else if tok.type === 'italic'}<em>{tok.value}</em>
          {:else}{tok.value}{/if}
        {/each}
      </div>
    {:else if block.type === 'paragraph'}
      <p class="md-p">
        {#each parseInline(block.text) as tok}
          {#if tok.type === 'code'}<code>{tok.value}</code>
          {:else if tok.type === 'bold'}<strong>{tok.value}</strong>
          {:else if tok.type === 'italic'}<em>{tok.value}</em>
          {:else}{tok.value}{/if}
        {/each}
      </p>
    {:else if block.type === 'list'}
      {#if block.ordered}
        <ol class="md-list">
          {#each block.items as item}
            <li>
              {#each parseInline(item) as tok}
                {#if tok.type === 'code'}<code>{tok.value}</code>
                {:else if tok.type === 'bold'}<strong>{tok.value}</strong>
                {:else if tok.type === 'italic'}<em>{tok.value}</em>
                {:else}{tok.value}{/if}
              {/each}
            </li>
          {/each}
        </ol>
      {:else}
        <ul class="md-list">
          {#each block.items as item}
            <li>
              {#each parseInline(item) as tok}
                {#if tok.type === 'code'}<code>{tok.value}</code>
                {:else if tok.type === 'bold'}<strong>{tok.value}</strong>
                {:else if tok.type === 'italic'}<em>{tok.value}</em>
                {:else}{tok.value}{/if}
              {/each}
            </li>
          {/each}
        </ul>
      {/if}
    {:else if block.type === 'table'}
      <div class="table-wrap">
        <table class="md-table">
          <thead>
            <tr>
              {#each block.headers as h}
                <th>{h}</th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each block.rows as row}
              <tr>
                {#each row as cell}
                  <td>
                    {#each parseInline(cell) as tok}
                      {#if tok.type === 'code'}<code>{tok.value}</code>
                      {:else if tok.type === 'bold'}<strong>{tok.value}</strong>
                      {:else if tok.type === 'italic'}<em>{tok.value}</em>
                      {:else}{tok.value}{/if}
                    {/each}
                  </td>
                {/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {:else if block.type === 'image'}
      <figure class="md-figure">
        <img src={block.src} alt={block.alt} class="md-img" />
        {#if block.alt && block.alt !== 'Deliverable image'}
          <figcaption>{block.alt}</figcaption>
        {/if}
      </figure>
    {:else if block.type === 'mermaid'}
      {#if mermaidSvgs[block.id]}
        <div class="mermaid-frame">
          {@html mermaidSvgs[block.id]}
        </div>
      {:else}
        <pre class="md-code">{block.code}</pre>
      {/if}
    {:else if block.type === 'code'}
      <pre class="md-code">{block.code}</pre>
    {/if}
  {/each}
</div>

<style>
  .deliverable-body {
    display: flex;
    flex-direction: column;
    gap: 8px;
    font-size: 12.5px;
    line-height: 1.5;
  }
  .md-h {
    font-weight: 600;
    margin-top: 2px;
  }
  .md-h1 { font-size: 14px; }
  .md-h2 { font-size: 13px; }
  .md-h3, .md-h4 { font-size: 12px; color: var(--muted); }
  .md-p {
    margin: 0;
  }
  .md-list {
    margin: 0;
    padding-left: 18px;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .table-wrap {
    overflow-x: auto;
    border-radius: 8px;
    border: 1px solid var(--border);
  }
  .md-table {
    width: 100%;
    border-collapse: collapse;
    font-size: 11.5px;
  }
  .md-table th,
  .md-table td {
    text-align: left;
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
  }
  .md-table th {
    background: var(--surface-muted);
    font-weight: 600;
  }
  .md-table tr:last-child td {
    border-bottom: none;
  }
  .md-figure {
    margin: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .md-img {
    max-width: 100%;
    height: auto;
    border-radius: 8px;
    border: 1px solid var(--border);
    display: block;
  }
  .md-figure figcaption {
    font-size: 11px;
    color: var(--muted);
  }
  .mermaid-frame {
    padding: 8px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface-muted);
    overflow-x: auto;
  }
  .md-code {
    margin: 0;
    padding: 8px;
    border-radius: 8px;
    background: var(--surface-muted);
    font-size: 11px;
    overflow-x: auto;
    white-space: pre-wrap;
    word-break: break-word;
  }
</style>
