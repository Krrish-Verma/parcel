export const CHUNK_SIZE = 4 * 1024 * 1024
export const MAX_SIZE = CHUNK_SIZE * 16_384

export interface Manifest {
  filename: string
  size: number
  hashes: string[]
  hours: number
}

export interface Status {
  id: string
  content_id: string
  confirmed: number[]
  confirmed_bytes: number
  expires: number
  complete: boolean
  sharing: boolean
}

export interface Session {
  id: string
  owner: string
  filename: string
  size: number
  contentId: string
  expires: number
  link?: string
}

export function manifestText(size: number, hashes: string[]) {
  return `parcel-v1\n${size}\n${CHUNK_SIZE}\n${hashes.join('\n')}\n`
}

export function fileSize(size: number) {
  const units = ['B', 'KiB', 'MiB', 'GiB']
  const index = units.findIndex((_, i) => size < 1024 ** (i + 1))
  const unit = index === -1 ? units.length - 1 : index
  return `${new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 }).format(size / 1024 ** unit)} ${units[unit]}`
}

export function expiration(seconds: number) {
  return new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(seconds * 1000)
}
