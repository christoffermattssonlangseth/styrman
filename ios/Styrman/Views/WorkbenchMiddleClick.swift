import SwiftUI
import UIKit

/// A third-button click closes a tab without stealing touch, primary click,
/// contextual menu, or drag gestures from SwiftUI's tab controls.
struct WorkbenchMiddleClick: UIViewRepresentable {
    let action: () -> Void

    func makeUIView(context: Context) -> Region {
        let view = Region()
        view.action = action
        return view
    }

    func updateUIView(_ view: Region, context: Context) { view.action = action }

    final class Region: UIView, UIGestureRecognizerDelegate {
        var action: (() -> Void)?
        private lazy var middle: UITapGestureRecognizer = {
            let tap = UITapGestureRecognizer(target: self, action: #selector(clicked))
            tap.buttonMaskRequired = .button(3)
            tap.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
            tap.cancelsTouchesInView = false
            tap.delegate = self
            return tap
        }()
        private weak var attached: UIWindow?

        override func didMoveToWindow() {
            super.didMoveToWindow()
            attached?.removeGestureRecognizer(middle)
            attached = window
            window?.addGestureRecognizer(middle)
        }

        override func point(inside point: CGPoint, with event: UIEvent?) -> Bool { false }

        override func gestureRecognizerShouldBegin(_ gestureRecognizer: UIGestureRecognizer) -> Bool {
            bounds.contains(gestureRecognizer.location(in: self))
        }

        @objc private func clicked() { action?() }
    }
}
