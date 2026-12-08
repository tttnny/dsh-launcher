import { Message } from '@arco-design/web-vue'
import { api } from '@/api'

export function useCopy() {
  async function copy(text: string | (() => Promise<string>), msg = '已复制') {
    let err = ''
    try {
      if (typeof text === 'string') await navigator.clipboard.writeText(text)
      else {
        const data = text().then(
          (v) => new Blob([v], { type: 'text/plain' }),
          (e) => {
            err = e instanceof Error ? e.message : String(e)
            throw e
          },
        )
        void data.catch(() => {})
        await navigator.clipboard.write([
          new ClipboardItem({ 'text/plain': data }),
        ])
      }
      Message.success(msg)
      return true
    } catch {
      Message.error(err || '复制失败，请手动选择后复制')
      return false
    }
  }
  const copyInstanceAddress = (id: string, isCur = () => true) =>
    copy(async () => {
      const url = await api.getInstanceAddress(id)
      if (!isCur()) throw new Error('实例已切换，请重新复制')
      return url
    }, '地址已复制')
  return { copy, copyInstanceAddress }
}
