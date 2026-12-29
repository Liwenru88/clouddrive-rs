import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

export default defineConfig({
  plugins: [react(), tailwindcss()],
  clearScreen: false,
  server: {
    host: '127.0.0.1',
    port: 1420,
    strictPort: true,
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:19798',
        changeOrigin: true,
        ws: true,
      },
      '/stream': {
        target: 'http://127.0.0.1:19798',
        changeOrigin: true,
      },
      '/strm': {
        target: 'http://127.0.0.1:19798',
        changeOrigin: true,
      },
      '/dav': {
        target: 'http://127.0.0.1:19798',
        changeOrigin: true,
      },
    },
  },
});
