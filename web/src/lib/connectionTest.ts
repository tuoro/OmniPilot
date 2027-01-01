import { reactive } from 'vue'
import { errorMessage } from '../api/client'

export interface RowNote {
  tone: 'busy' | 'good' | 'warn'
  text: string
}

interface TestResult {
  ok: boolean
  message: string
  version?: string | null
  status_code?: number | null
}

function describe(result: TestResult): RowNote {
  if (result.ok) {
    return { tone: 'good', text: result.version ? `连接正常，版本 ${result.version}` : '连接正常' }
  }
  const reason =
    result.message.trim() || (result.status_code ? `返回状态 ${result.status_code}` : '没有回应')
  return { tone: 'warn', text: `连接失败：${reason}` }
}

/** 站点、下载器、媒体服务器共用：测试结果显示在各自那一行里。 */
export function useConnectionTest(test: (id: number) => Promise<TestResult>) {
  const notes = reactive<Record<number, RowNote>>({})
  async function run(id: number): Promise<void> {
    if (notes[id]?.tone === 'busy') return
    notes[id] = { tone: 'busy', text: '正在测试连接…' }
    try {
      notes[id] = describe(await test(id))
    } catch (error) {
      notes[id] = { tone: 'warn', text: errorMessage(error, '测试没有成功') }
    }
  }
  return { notes, run }
}
