import { defineConfig } from 'vitest/config';
import react from '@vitejs/plugin-react';

// Dev: the dashboard runs on 127.0.0.1:5173 and proxies /api (REST and the
// /api/ws WebSocket) to the routerlab backend on 127.0.0.1:7900.
// Build: emits dist/ with root-absolute asset paths; the backend serves it at /.
export default defineConfig({
  plugins: [react()],
  base: '/',
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:7900',
        changeOrigin: false,
        ws: true,
      },
    },
  },
  preview: {
    host: '127.0.0.1',
    port: 4173,
    strictPort: true,
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: true,
    chunkSizeWarningLimit: 800,
  },
  test: {
    environment: 'node',
    include: ['src/**/*.test.ts'],
  },
});
