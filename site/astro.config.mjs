import { defineConfig } from 'astro/config';

export default defineConfig({
  site: 'https://torrie.download',
  // docs.html, served at /docs as before (not /docs/).
  build: { format: 'file' },
  // Plain <pre><code> and straight quotes, as written.
  markdown: { syntaxHighlight: false, smartypants: false },
});
