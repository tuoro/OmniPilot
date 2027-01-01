/**
 * 页面滚动。电脑上由 #app-content 自己滚动；手机上是整页滚动，内容才能铺到浏览器工具栏
 * 后面（样式见 base.css）。手机打开弹层时锁住页面，滚动位置由这里记着。
 */
const html = document.documentElement
const phone = window.matchMedia('(max-width: 700px)')
let locks = 0
let lockedTop = 0

function content(): HTMLElement | null {
  return document.getElementById('app-content')
}

function scroller(): HTMLElement {
  return (phone.matches ? null : content()) ?? html
}

function locked(): boolean {
  return html.classList.contains('locked')
}

export function pageTop(): number {
  return locked() ? lockedTop : scroller().scrollTop
}

/** 离页面底部还有多远。 */
export function pageRest(): number {
  const { scrollHeight, scrollTop, clientHeight } = scroller()
  return scrollHeight - scrollTop - clientHeight
}

export function scrollPageToTop(): void {
  if (locked()) {
    lockedTop = 0
    content()?.style.setProperty('top', '0')
  } else {
    scroller().scrollTop = 0
  }
}

/** 监听页面滚动，返回取消函数。 */
export function watchPageScroll(onScroll: () => void): () => void {
  const run = (): void => {
    if (!locked()) onScroll()
  }
  const targets = [window, content()]
  for (const target of targets) target?.addEventListener('scroll', run, { passive: true })
  return () => {
    for (const target of targets) target?.removeEventListener('scroll', run)
  }
}

export function lockPage(): void {
  locks += 1
  if (locks > 1 || !phone.matches) return
  lockedTop = html.scrollTop
  content()?.style.setProperty('top', `${-lockedTop}px`)
  html.classList.add('locked')
}

export function unlockPage(): void {
  locks -= 1
  if (locks > 0 || !locked()) return
  html.classList.remove('locked')
  content()?.style.removeProperty('top')
  html.scrollTop = lockedTop
}
