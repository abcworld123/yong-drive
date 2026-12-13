import { fileURLToPath } from 'url';
import path from 'path';
import type { NextConfig } from 'next';

const dirname = path.dirname(fileURLToPath(import.meta.url));

const nextConfig: NextConfig = {
  // reactStrictMode: true,
  output: 'standalone',
  async headers() {
    return [{ source: '/', headers: [{ key: 'Cache-Control', value: 'no-cache' }] }];
  },
  turbopack: {
    resolveAlias: {
      svg: path.resolve(dirname, './components/assets/svg'),
    },
  },
};

export default nextConfig;
