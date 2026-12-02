import { Message } from '@arco-design/web-vue'
import { api } from '@/api'

export function useCopy() {
  async function copy(
    text: string | (() => Promise<string>),
    successMessage = '已复制',
  ): Promise<boolean> {
    let readError = ''
    try {
      if (typeof text === 'string') {
        await navigator.clipboard.writeText(text)
      } else {
        const data = text().then(
          (value) => new Blob([value], { type: 'text/plain' }),
          (error) => {
            readError = error instanceof Error ? error.message : String(error)
            throw error
          },
        )
        void data.catch(() => {})
        await navigator.clipboard.write([
          new ClipboardItem({ 'text/plain': data }),
        ])
      }
      Message.success(successMessage)
      return true
    } catch {
      Message.error(readError || '复制失败，请手动选择后复制')
      return false
    }
  }

  function copyInstanceAddress(instanceId: string, isCurrent = () => true) {
    return copy(async () => {
      const url = await api.getInstanceAddress(instanceId)
      if (!isCurrent()) throw new Error('实例已切换，请重新复制')
      return url
    }, '地址已复制')
  }

  return { copy, copyInstanceAddress }
}
