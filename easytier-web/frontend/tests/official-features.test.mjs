import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createRequire } from 'node:module';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { resolve, join } from 'node:path';
const require = createRequire(import.meta.url);
const esbuild = createRequire(require.resolve('vite'))('esbuild');
test('new DNS, FEC and IPv6 settings survive the actual frontend serialization path', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'et-official-config-'));
    try {
        const outfile = join(dir, 'network.cjs');
        await esbuild.build({ entryPoints: [resolve('../frontend-lib/src/types/network.ts')], outfile, bundle: true, platform: 'node', format: 'cjs' });
        const { normalizeNetworkConfig, toBackendNetworkConfig } = require(outfile);
        for (const dns of [undefined, {}, { zone: [] }, { domain: 'mesh.test.', zone: [{ origin: 'example.test.', ttl: 0, records: [{ name: 'nas', type: 'AAAA', value: 'fd00::8', ttl: 60 }, { name: '@', type: 'TXT', value: '"hello"' }] }] }]) {
            const input = { instance_id: '11111111-1111-1111-1111-111111111111', networking_method: 2, listener_urls: [], peer_urls: [], dns,
                enable_udp_fec: true, enable_udp_fec_kcp: false, enable_udp_fec_quic: false,
                dhcpv6: true, dhcp_ipv6_cidr: 'fd77::/64', dhcp_ipv4_cidr: '10.77.0.0/24',
                port_forwards: [{ proto: 'tcp', bind_ip: '127.0.0.1', bind_port: 8080, dst_ip: '127.0.0.1', dst_port: 80, comment: 'test' }] };
            const saved = toBackendNetworkConfig(normalizeNetworkConfig(input));
            assert.deepEqual(saved.dns, dns);
            for (const key of ['enable_udp_fec', 'enable_udp_fec_kcp', 'enable_udp_fec_quic', 'dhcpv6', 'dhcp_ipv6_cidr', 'dhcp_ipv4_cidr']) assert.equal(saved[key], input[key], key);
            assert.equal(saved.port_forwards[0].comment, 'test');
        }
    } finally { await rm(dir, { recursive: true, force: true }); }
});
