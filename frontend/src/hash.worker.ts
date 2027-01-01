import { CHUNK_SIZE, manifestText, MAX_SIZE } from './protocol'

async function digest(data: ArrayBuffer) {
  const hash = await crypto.subtle.digest('SHA-256', data)
  return Array.from(new Uint8Array(hash), byte => byte.toString(16).padStart(2, '0')).join('')
}

self.onmessage = async ({ data: file }: MessageEvent<File>) => {
  try {
    if (file.size > MAX_SIZE) throw new Error('This file exceeds the 64 GiB protocol limit.')
    if (!crypto.subtle) throw new Error('Open Parcel through HTTPS or localhost to prepare files.')
    const hashes: string[] = []
    for (let offset = 0; offset < file.size; offset += CHUNK_SIZE) {
      hashes.push(await digest(await file.slice(offset, offset + CHUNK_SIZE).arrayBuffer()))
      self.postMessage({ prepared: Math.min(file.size, offset + CHUNK_SIZE) })
    }
    const contentId = await digest(new TextEncoder().encode(manifestText(file.size, hashes)).buffer)
    self.postMessage({ hashes, contentId })
  } catch (error) {
    self.postMessage({ error: error instanceof Error ? error.message : 'Unable to read the file.' })
  }
}
