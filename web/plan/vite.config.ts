import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { fileURLToPath } from 'node:url';

export default defineConfig({
  base: './',
  plugins: [svelte()],
  resolve: {
    alias: {
      '@xyflow/system': fileURLToPath(new URL('./node_modules/@xyflow/system', import.meta.url)),
    },
    dedupe: ['svelte', '@xyflow/system'],
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    assetsInlineLimit: 100_000,
  },
});
