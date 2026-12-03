import UIKit
import WebKit

/// 显示远程终端的页面：xterm.js（`client/mobile-terminal/`，构建时和 xterm.js 一起拷进 App 的 terminal 文件夹，
/// 见 scripts/terminal-page.sh），和桌面控制台、Android 是同一个终端。消息的格式见那里的 terminal.js。
///
/// 属于 TerminalSession（整个应用一份），界面只是把它放进来、拿走：离开终端界面再回来，显示的内容都还在。
/// 不拿键盘焦点：键盘在原生那边（TerminalController 的 KeyField），页面里的 xterm 只负责显示和手势。都在主线程上用
final class TerminalWebView: UIView, WKNavigationDelegate {
    /// 页面发来的消息（主线程）
    var onMessage: ((JSON) -> Void)?
    /// 页面的进程没了（系统在后台收回了内存、崩溃）：这个页面不能再用了
    var onGone: (() -> Void)?

    /// 和页面的背景一样（index.html），页面出来之前不闪白
    static let background = UIColor(red: 11 / 255, green: 13 / 255, blue: 20 / 255, alpha: 1)

    private let web: WKWebView
    private var ready = false
    private var released = false
    /// 页面好之前要调用的（按顺序）：好了一起执行
    private var pending: [String] = []

    init(fontSize: Int) {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.dataDetectorTypes = []
        let content = WKUserContentController()
        config.userContentController = content
        web = WKWebView(frame: .zero, configuration: config)
        super.init(frame: .zero)
        content.add(WeakMessageHandler(self), name: "airhand")
        backgroundColor = Self.background
        web.isOpaque = false
        web.backgroundColor = Self.background
        web.scrollView.backgroundColor = Self.background
        // 手势都由页面里的 terminal.js 处理：网页自己不滚动、不缩放
        web.scrollView.isScrollEnabled = false
        web.scrollView.bounces = false
        web.scrollView.contentInsetAdjustmentBehavior = .never
        web.scrollView.pinchGestureRecognizer?.isEnabled = false
        web.navigationDelegate = self
        #if DEBUG
        // 调试版可以用 Mac 上的 Safari（开发 → 设备）看页面
        web.isInspectable = true
        #endif
        web.frame = bounds
        web.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        addSubview(web)
        load(fontSize: fontSize)
    }

    required init?(coder: NSCoder) { fatalError() }

    private func load(fontSize: Int) {
        guard let index = Bundle.main.url(forResource: "index", withExtension: "html", subdirectory: "terminal") else {
            Log.warn("the terminal page isn't in the app bundle (scripts/terminal-page.sh)")
            return
        }
        var c = URLComponents(url: index, resolvingAgainstBaseURL: false)
        c?.queryItems = [URLQueryItem(name: "font", value: String(fontSize))]
        web.loadFileURL(c?.url ?? index, allowingReadAccessTo: index.deletingLastPathComponent())
    }

    /// 页面发来的消息（WKScriptMessageHandler，主线程）
    fileprivate func received(_ body: Any) {
        guard !released, let s = body as? String, let m = Json.parse(s) else { return }
        if m.str("t") == "ready" {
            ready = true
            let scripts = pending
            pending.removeAll()
            for script in scripts { web.evaluateJavaScript(script, completionHandler: nil) }
        }
        onMessage?(m)
    }

    /// 调用页面里的 `airhand.<fn>(args…)`（参数按 JSON 传过去）。页面还没好时先记下来
    func call(_ fn: String, _ args: Any...) {
        guard !released else { return }
        let script = "airhand.\(fn).apply(null, \(Json.string(args)))"
        if ready {
            web.evaluateJavaScript(script, completionHandler: nil)
        } else {
            pending.append(script)
        }
    }

    /// 最近 `max` 行的文字（"复制文字"）。页面还没好时是空的
    func copyText(_ max: Int, _ done: @escaping (String) -> Void) {
        guard ready, !released else {
            done("")
            return
        }
        web.evaluateJavaScript("airhand.copyText(\(max))") { r, _ in done((r as? String) ?? "") }
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        Log.warn("the terminal page's web content process terminated")
        guard !released else { return }
        ready = false
        onGone?()
    }

    /// 会话结束了（或者换了一个新的页面）：这个页面不要了
    func release() {
        guard !released else { return }
        released = true
        pending.removeAll()
        onMessage = nil
        onGone = nil
        web.configuration.userContentController.removeScriptMessageHandler(forName: "airhand")
        web.navigationDelegate = nil
        web.stopLoading()
        removeFromSuperview()
    }
}

/// WKUserContentController 强引用消息的接收者：经过它弱引用页面，不然页面一直释放不了
private final class WeakMessageHandler: NSObject, WKScriptMessageHandler {
    weak var target: TerminalWebView?

    init(_ target: TerminalWebView) { self.target = target }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.received(message.body)
    }
}
