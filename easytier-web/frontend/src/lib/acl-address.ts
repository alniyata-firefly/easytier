import { IPv4, IPv6 } from 'ip-num/IPNumber';
import { IPv4CidrRange, IPv6CidrRange } from 'ip-num/IPRange';

export function normalizeAclAddress(value: string): string {
    const address = value.trim();
    if (address.includes('/')) {
        if (address.includes(':')) IPv6CidrRange.fromCidr(address);
        else IPv4CidrRange.fromCidr(address);
        return address;
    }
    if (address.includes(':')) return `${IPv6.fromString(address).toString()}/128`;
    return `${IPv4.fromString(address).toString()}/32`;
}
