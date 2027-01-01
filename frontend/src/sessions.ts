import type { Session } from './protocol'

let database: Promise<IDBDatabase> | undefined

function open() {
  database ??= new Promise((resolve, reject) => {
    const request = indexedDB.open('parcel', 1)
    request.onupgradeneeded = () => request.result.createObjectStore('sessions', { keyPath: 'id' })
    request.onerror = () => reject(request.error)
    request.onsuccess = () => resolve(request.result)
  })
  return database
}

async function run<T>(mode: IDBTransactionMode, action: (store: IDBObjectStore) => IDBRequest<T>) {
  const db = await open()
  return new Promise<T>((resolve, reject) => {
    const tx = db.transaction('sessions', mode)
    const request = action(tx.objectStore('sessions'))
    tx.oncomplete = () => resolve(request.result)
    tx.onerror = tx.onabort = () => reject(tx.error)
  })
}

export const listSessions = () => run('readonly', store => store.getAll() as IDBRequest<Session[]>)
export const saveSession = (session: Session) => run('readwrite', store => store.put(session))
export const forgetSession = (id: string) => run('readwrite', store => store.delete(id))
