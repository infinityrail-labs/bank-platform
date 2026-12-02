// Load test for the bank service (k6). It signs up customers, opens accounts, deposits, and transfers between two
// hot accounts, which is the worst case for database lock contention.
//
//   docker run --rm -i --network host -e BASE=http://localhost:8080 -e ADMIN_TOKEN=... grafana/k6 run - < loadtest/k6.js
//
// The server needs ADMIN_TOKEN set (a deposit is an admin action) and TRUST_PROXY=true, because the per-address
// rate limits would otherwise stop one test machine. The script spreads X-Forwarded-For to look like many clients.
// Only run it against a test server: it creates a customer and moves test money.
import http from 'k6/http';
import { check } from 'k6';

const BASE = __ENV.BASE || 'http://localhost:8080';
const ADMIN = __ENV.ADMIN_TOKEN || '';
export const options = {
  scenarios: {
    transfers: { executor: 'constant-arrival-rate', rate: 50, timeUnit: '1s', duration: '30s', preAllocatedVUs: 50 },
  },
  thresholds: { http_req_failed: ['rate<0.01'], http_req_duration: ['p(95)<500'] },
};

function call(method, path, body, token, ip) {
  const headers = { 'content-type': 'application/json', 'x-forwarded-for': ip };
  if (token) headers.authorization = `Bearer ${token}`;
  return http.request(method, BASE + path, body ? JSON.stringify(body) : null, { headers });
}

export function setup() {
  const ip = '10.0.0.1';
  const email = `load-${Date.now()}@example.com`;
  call('POST', '/auth/register', { email, password: 'load test passphrase' }, null, ip);
  const token = call('POST', '/auth/login', { email, password: 'load test passphrase' }, null, ip).json('token');
  const a = call('POST', '/accounts', { owner: 'A', currency: 'INR' }, token, ip).json('id');
  const b = call('POST', '/accounts', { owner: 'B', currency: 'INR' }, token, ip).json('id');
  call('POST', `/accounts/${a}/deposit`, { amount_minor: 100000000 }, ADMIN, ip);
  return { token, a, b };
}

export default function (d) {
  const ip = `10.1.${__VU % 250}.${__ITER % 250}`;
  const r = call('POST', '/transfers', { from: d.a, to: d.b, amount_minor: 100 }, d.token, ip);
  check(r, { 'transfer ok': (x) => x.status === 200 || x.status === 201 });
}
