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
      const statuses = await api.listInstanceStatus()
      if (!isCurrent()) throw new Error('实例已切换，请重新复制')
      const url = statuses.find((status) => status.id === instanceId)?.url
      if (!url) throw new Error('当前没有可复制的本机地址')
      return url
    }, '地址已复制')
  }

  return { copy, copyInstanceAddress }
}
