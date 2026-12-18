// Halo: three agent cursors and nothing else.
//
// Codex (white), Claude (orange) and Gemini (Google's colors) sit on the code editor in front.
// When the editor, or the coding agent working in it (Claude, Codex, Antigravity), shows a
// multiple-choice prompt, each of the three picks an option and its cursor moves onto it.
// When they differ, a small bubble opens from the cursors where they argue one round; then the
// majority's cursor clicks the winning option (through Accessibility, AXPress: your own mouse
// never moves).
//
// Safety: prompts that ask for permission (run a command, delete, allow access, trust …) are
// never clicked. The bubble says the prompt needs you and the cursors keep their hands off.
// Clicks only land on elements inside the front editor window.
//
// Every question, pick and argument goes to <repo>/.halo/handoff.md (written by the Rust core),
// the agents' shared notebook.
#import <Cocoa/Cocoa.h>
#import "cursors.h"
#import "fixcore.h"

static NSString *const kAgents[3] = {@"codex", @"claude", @"gemini"};

static NSString *AgentName(NSString *a) {
  return [a isEqual:@"codex"] ? @"Codex" : [a isEqual:@"claude"] ? @"Claude" : @"Gemini";
}
static NSArray *AgentColors(NSString *a) {
  if ([a isEqual:@"codex"]) return @[ @"#FFFFFF" ];
  if ([a isEqual:@"claude"]) return @[ @"#E8743B" ];
  return @[ @"#4285F4", @"#EA4335", @"#FBBC05", @"#34A853" ];
}

static CGFloat PrimaryH(void) { return NSScreen.screens.firstObject.frame.size.height; }

#pragma mark - Reading the editor

// One option of a choice prompt.
@interface TOption : NSObject
@property(copy) NSString *text;
@property NSRect frame;  // CG, top-left origin
@property(strong) id element;  // AXUIElementRef, or an NSButton for the test window
@end
@implementation TOption
@end

static NSString *TText(AXUIElementRef e) {
  NSString *t = ACAXString(e, kAXTitleAttribute);
  if (!t.length) t = ACAXString(e, kAXDescriptionAttribute);
  if (!t.length) t = ACAXString(e, kAXValueAttribute);
  return t ?: @"";
}

// The text inside an element whose own title is empty (web buttons hold their label in children).
static void TChildText(AXUIElementRef e, int depth, NSMutableArray *out) {
  if (depth > 4 || out.count > 8) return;
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(kids) && i < 20; i++) {
      AXUIElementRef k = (AXUIElementRef)CFArrayGetValueAtIndex(kids, i);
      NSString *r = ACAXString(k, kAXRoleAttribute);
      if ([r isEqual:@"AXStaticText"]) {
        NSString *t = TText(k);
        if (t.length) [out addObject:t];
      } else {
        TChildText(k, depth + 1, out);
      }
    }
  }
  if (kids) CFRelease(kids);
}

static void TWalk(AXUIElementRef e, NSRect win, int depth, NSMutableArray *buttons, NSMutableArray *texts, int *budget) {
  if (depth > 45 || --(*budget) < 0) return;
  NSString *role = ACAXString(e, kAXRoleAttribute) ?: @"";
  static NSSet *pressable;
  if (!pressable) pressable = [NSSet setWithArray:@[ @"AXButton", @"AXRadioButton", @"AXMenuItem", @"AXRow", @"AXCell", @"AXLink" ]];
  NSRect f;
  BOOL hasFrame = ACAXFrame(e, &f) && f.size.width >= 6 && f.size.height >= 6 && NSContainsRect(win, f);
  if (hasFrame && [pressable containsObject:role]) {
    NSString *t = TText(e);
    if (!t.length) {
      NSMutableArray *parts = [NSMutableArray array];
      TChildText(e, 0, parts);
      t = [parts componentsJoinedByString:@" "];
    }
    if (t.length) {
      TOption *o = [TOption new];
      o.text = [t stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
      o.frame = f;
      o.element = (__bridge id)e;
      [buttons addObject:@{@"o" : o, @"role" : role}];
    }
  } else if (hasFrame && [role isEqual:@"AXStaticText"]) {
    NSString *t = TText(e);
    if (t.length > 6) [texts addObject:@{@"t" : t, @"f" : [NSValue valueWithRect:f]}];
  }
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(kids) && i < 300; i++) TWalk((AXUIElementRef)CFArrayGetValueAtIndex(kids, i), win, depth + 1, buttons, texts, budget);
  }
  if (kids) CFRelease(kids);
}

// "1. Foo", "2) Bar", "3 Baz", "A. Qux": the option's number (1-based), or 0.
static int TNumber(NSString *s, NSString **rest) {
  static NSRegularExpression *re;
  if (!re) re = [NSRegularExpression regularExpressionWithPattern:@"^\\s*(?:\\(?([1-9])|([A-Ha-h]))[.):]\\s*(\\S.*)$|^\\s*([1-9])\\s+(\\S.*)$" options:NSRegularExpressionDotMatchesLineSeparators error:nil];
  NSTextCheckingResult *m = [re firstMatchInString:s options:0 range:NSMakeRange(0, s.length)];
  if (!m) return 0;
  for (NSUInteger g = 1; g <= 4; g++) {
    NSRange r = [m rangeAtIndex:g];
    if (r.location == NSNotFound) continue;
    NSString *v = [s substringWithRange:r];
    NSUInteger tr = g == 4 ? 5 : 3;
    if (rest) *rest = [[s substringWithRange:[m rangeAtIndex:tr]] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    unichar c = [v.uppercaseString characterAtIndex:0];
    return c >= 'A' ? c - 'A' + 1 : c - '0';
  }
  return 0;
}

// Find one multiple-choice prompt among the window's buttons: options numbered 1..k (k ≥ 2),
// stacked or in a row, close together; or a set of radio buttons. Returns nil when none.
static NSDictionary *TFindChoice(NSArray *buttons, NSArray *texts) {
  NSMutableDictionary<NSNumber *, TOption *> *byNum = [NSMutableDictionary dictionary];
  for (NSDictionary *b in buttons) {
    TOption *o = b[@"o"];
    NSString *rest = nil;
    int n = TNumber(o.text, &rest);
    if (n && !byNum[@(n)]) {
      TOption *c = [TOption new];
      c.text = rest.length ? rest : o.text;
      c.frame = o.frame;
      c.element = o.element;
      byNum[@(n)] = c;
    }
  }
  NSMutableArray<TOption *> *opts = [NSMutableArray array];
  for (int n = 1; byNum[@(n)]; n++) [opts addObject:byNum[@(n)]];
  if (opts.count >= 2) {
    // Close together: all within 500pt of the first.
    NSRect u = opts[0].frame;
    for (TOption *o in opts) u = NSUnionRect(u, o.frame);
    if (u.size.height > 500 || u.size.width > 900) opts = [NSMutableArray array];
  } else {
    [opts removeAllObjects];
  }
  if (opts.count < 2) {
    for (NSDictionary *b in buttons) if ([b[@"role"] isEqual:@"AXRadioButton"]) [opts addObject:b[@"o"]];
    if (opts.count < 2) return nil;
  }
  // The question: the nearest text above the first option, preferring one that asks.
  NSRect first = opts[0].frame;
  NSString *q = nil;
  CGFloat best = 1e9;
  for (NSDictionary *t in texts) {
    NSRect f = [t[@"f"] rectValue];
    CGFloat dy = first.origin.y - NSMaxY(f);
    if (dy < -4 || dy > 260) continue;
    BOOL taken = NO;
    for (TOption *o in opts) if ([o.text isEqual:t[@"t"]] || [o.text containsString:t[@"t"]]) taken = YES;
    if (taken) continue;
    CGFloat score = dy - ([t[@"t"] hasSuffix:@"?"] ? 120 : 0);
    if (score < best) { best = score; q = t[@"t"]; }
  }
  return @{@"question" : q ?: @"Which option?", @"options" : opts};
}

// Prompts that ask for permission are never clicked by the cursors.
static BOOL TNeedsPerson(NSString *question, NSArray<TOption *> *opts) {
  NSMutableString *all = [question.lowercaseString mutableCopy];
  for (TOption *o in opts) [all appendFormat:@" | %@", o.text.lowercaseString];
  NSArray *words = @[ @"allow", @"permission", @"approve", @"deny", @"run ", @"run this", @"execute", @"command", @"delete", @"remove",
                      @"trust", @"access", @"don't ask", @"do not ask", @"always", @"proceed", @"overwrite", @"sudo", @"install",
                      @"push", @"deploy", @"force", @"reset", @"discard", @"bypass", @"credentials", @"password", @"pay" ];
  for (NSString *w in words) if ([all containsString:w]) return YES;
  return NO;
}

#pragma mark - The bubble

@interface TBubble : NSPanel
@property(strong) NSTextField *label;
- (void)show:(NSAttributedString *)text near:(NSPoint)cgPoint;
@end

@implementation TBubble
- (instancetype)init {
  self = [super initWithContentRect:NSMakeRect(0, 0, 360, 80) styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:YES];
  self.opaque = NO;
  self.backgroundColor = NSColor.clearColor;
  self.hasShadow = YES;
  self.ignoresMouseEvents = YES;
  self.level = NSStatusWindowLevel;
  self.hidesOnDeactivate = NO;
  self.releasedWhenClosed = NO;
  self.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
  NSView *bg = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 360, 80)];
  bg.wantsLayer = YES;
  bg.layer.backgroundColor = [NSColor colorWithWhite:0.09 alpha:0.94].CGColor;
  bg.layer.cornerRadius = 12;
  bg.layer.borderWidth = 1;
  bg.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.12].CGColor;
  self.contentView = bg;
  self.label = [NSTextField wrappingLabelWithString:@""];
  self.label.frame = NSMakeRect(12, 10, 336, 60);
  self.label.textColor = NSColor.whiteColor;
  [bg addSubview:self.label];
  return self;
}

- (void)show:(NSAttributedString *)text near:(NSPoint)cg {
  self.label.attributedStringValue = text;
  NSSize s = [self.label sizeThatFits:NSMakeSize(336, 1000)];
  CGFloat h = ceil(s.height) + 20;
  self.label.frame = NSMakeRect(12, 10, 336, ceil(s.height));
  NSPoint p = NSMakePoint(cg.x, PrimaryH() - cg.y);  // to Cocoa
  NSRect f = NSMakeRect(round(p.x), round(p.y - h), 360, h);
  NSScreen *scr = NSScreen.mainScreen;
  for (NSScreen *s2 in NSScreen.screens) if (NSPointInRect(p, s2.frame)) scr = s2;
  NSRect vis = scr.visibleFrame;
  if (NSMaxX(f) > NSMaxX(vis)) f.origin.x = NSMaxX(vis) - f.size.width - 8;
  if (f.origin.y < vis.origin.y) f.origin.y = vis.origin.y + 8;
  [self setFrame:f display:YES];
  if (!self.isVisible) {
    self.alphaValue = 0;
    [self orderFrontRegardless];
  }
  [NSAnimationContext runAnimationGroup:^(NSAnimationContext *c) { c.duration = 0.2; self.animator.alphaValue = 1; }];
}
@end

#pragma mark - App

typedef NS_ENUM(int, TState) { TIdle, TVoting, TArguing, TClicking, THeld };

@interface Trio : NSObject <NSApplicationDelegate>
@property(strong) NSStatusItem *item;
@property(strong) NSMutableDictionary<NSString *, NSPanel *> *panels;
@property(strong) NSMutableDictionary<NSString *, NSValue *> *tips;  // agent -> CG tip point
@property(strong) TBubble *bubble;
@property TState state;
@property(copy) NSString *current;           // fingerprint of the prompt being worked on
@property(strong) NSMutableSet *handled;     // fingerprints done (clicked, held, failed)
@property(strong) NSDictionary *choice;      // { question, options }
@property NSRect win;                        // the editor window (CG)
@property pid_t pid;
@property(copy) NSString *appName;
@property BOOL paused;
@property(strong) NSWindow *testWindow;
@property(strong) NSDate *bubbleUntil;
@end

@implementation Trio

- (NSString *)repo {
  NSString *r = [NSUserDefaults.standardUserDefaults stringForKey:@"repo"];
  return r.length ? r : [NSHomeDirectory() stringByAppendingPathComponent:@"Agent-dock/halo"];
}

- (void)applicationDidFinishLaunching:(NSNotification *)n {
  self.panels = [NSMutableDictionary dictionary];
  self.tips = [NSMutableDictionary dictionary];
  self.handled = [NSMutableSet set];
  self.bubble = [TBubble new];
  free(fx_init());
  NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt : @YES};
  AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);

  self.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
  self.item.button.title = @"◢◤◢";
  self.item.button.toolTip = @"Halo: three cursors";
  [self rebuildMenu];
  [NSTimer scheduledTimerWithTimeInterval:1.0 target:self selector:@selector(tick) userInfo:nil repeats:YES];
  if ([NSProcessInfo.processInfo.arguments containsObject:@"--test"])
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ [self showTest]; });
}

- (void)rebuildMenu {
  NSMenu *m = [NSMenu new];
  [m addItemWithTitle:[NSString stringWithFormat:@"Repo: %@", self.repo.lastPathComponent] action:nil keyEquivalent:@""];
  [m addItemWithTitle:@"Choose repo…" action:@selector(chooseRepo) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Open handoff.md" action:@selector(openHandoff) keyEquivalent:@""].target = self;
  [m addItem:NSMenuItem.separatorItem];
  [m addItemWithTitle:self.paused ? @"Resume cursors" : @"Pause cursors" action:@selector(togglePause) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Show a test prompt" action:@selector(showTest) keyEquivalent:@""].target = self;
  [m addItem:NSMenuItem.separatorItem];
  [m addItemWithTitle:@"Quit Halo" action:@selector(terminate:) keyEquivalent:@"q"];
  self.item.menu = m;
}

- (void)chooseRepo {
  NSOpenPanel *p = [NSOpenPanel openPanel];
  p.canChooseDirectories = YES;
  p.canChooseFiles = NO;
  p.directoryURL = [NSURL fileURLWithPath:self.repo];
  [NSApp activateIgnoringOtherApps:YES];
  if ([p runModal] == NSModalResponseOK) {
    [NSUserDefaults.standardUserDefaults setObject:p.URL.path forKey:@"repo"];
    [self rebuildMenu];
  }
}

- (void)openHandoff {
  NSString *p = [self.repo stringByAppendingPathComponent:@".halo/handoff.md"];
  if (![NSFileManager.defaultManager fileExistsAtPath:p]) fx_trio_record(self.repo.UTF8String, "Notebook opened.");
  [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:p]];
}

- (void)togglePause {
  self.paused = !self.paused;
  if (self.paused) {
    for (NSPanel *p in self.panels.allValues) [p orderOut:nil];
    [self.bubble orderOut:nil];
  }
  [self rebuildMenu];
}

// A window of our own with a made-up choice prompt, to see the cursors work without an editor.
- (void)showTest {
  if (!self.testWindow) {
    NSWindow *w = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 520, 300) styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
    w.title = @"Halo test prompt";
    w.releasedWhenClosed = NO;
    NSTextField *q = [NSTextField labelWithString:@"Which state library should the settings screen use?"];
    q.frame = NSMakeRect(24, 240, 470, 22);
    [w.contentView addSubview:q];
    NSArray *opts = @[ @"1. Keep plain React useState in the screen", @"2. Add Zustand for a small shared store", @"3. Move it all into Redux Toolkit" ];
    for (NSUInteger i = 0; i < opts.count; i++) {
      NSButton *b = [NSButton buttonWithTitle:opts[i] target:self action:@selector(testPicked:)];
      b.frame = NSMakeRect(24, 190 - i * 44, 470, 32);
      b.alignment = NSTextAlignmentLeft;
      b.tag = i + 1;
      [w.contentView addSubview:b];
    }
    [w center];
    self.testWindow = w;
  }
  [self.handled removeAllObjects];
  [NSApp activateIgnoringOtherApps:YES];
  [self.testWindow makeKeyAndOrderFront:nil];
}

- (void)testPicked:(NSButton *)b {
  self.testWindow.title = [NSString stringWithFormat:@"Halo test prompt: option %ld clicked", (long)b.tag];
}

#pragma mark Pointers

- (NSPanel *)panelFor:(NSString *)agent {
  NSPanel *p = self.panels[agent];
  if (p) return p;
  p = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, 40, 40) styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:YES];
  p.opaque = NO;
  p.backgroundColor = NSColor.clearColor;
  p.hasShadow = NO;
  p.ignoresMouseEvents = YES;
  p.level = NSStatusWindowLevel;
  p.hidesOnDeactivate = NO;
  p.releasedWhenClosed = NO;
  p.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorStationary | NSWindowCollectionBehaviorIgnoresCycle;
  p.contentView = [[ACCursorView alloc] initWithFrame:NSMakeRect(0, 0, 40, 40)];
  self.panels[agent] = p;
  return p;
}

// Move an agent's pointer so its tip is at `tip` (CG coordinates), with a status tag.
- (void)move:(NSString *)agent to:(NSPoint)tip status:(NSString *)status live:(BOOL)live then:(void (^)(void))done {
  NSDictionary *info = @{@"agent" : agent, @"name" : AgentName(agent), @"colors" : AgentColors(agent), @"verb" : status, @"file" : @"",
                         @"live" : @(live), @"dark" : @([agent isEqual:@"codex"])};
  NSPanel *p = [self panelFor:agent];
  ACCursorView *v = (ACCursorView *)p.contentView;
  NSSize sz = [ACCursorView sizeFor:info];
  NSRect f = NSMakeRect(round(tip.x - kACTipX), round(PrimaryH() - tip.y - (sz.height - kACTipY)), sz.width, sz.height);
  if (![v.info isEqual:info]) { v.info = info; v.needsDisplay = YES; }
  self.tips[agent] = [NSValue valueWithPoint:tip];
  if (!p.isVisible) {
    [p setFrame:f display:YES];
    [p orderFrontRegardless];
    if (done) done();
  } else if (!NSEqualRects(p.frame, f)) {
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *c) {
      c.duration = 0.55;
      c.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
      [p.animator setFrame:f display:YES];
    } completionHandler:done];
  } else if (done) {
    done();
  }
}

- (void)hidePointers {
  for (NSPanel *p in self.panels.allValues) [p orderOut:nil];
}

// Idle: the three sit in a row near the editor's bottom-right corner, drifting a little.
- (void)park {
  for (int i = 0; i < 3; i++) {
    CGFloat jitter = (arc4random_uniform(9) - 4.0);
    NSPoint tip = NSMakePoint(NSMaxX(self.win) - 300 + i * 92 + jitter, NSMaxY(self.win) - 86 + (i % 2) * 6 + jitter / 2);
    [self move:kAgents[i] to:tip status:@"watching" live:NO then:nil];
  }
}

- (NSPoint)centerOf:(TOption *)o slot:(int)slot {
  NSRect f = o.frame;
  return NSMakePoint(NSMidX(f) - 30 + slot * 30, NSMidY(f) + 2);
}

#pragma mark Loop

- (void)tick {
  if (self.paused) return;
  if (self.bubbleUntil && self.bubbleUntil.timeIntervalSinceNow < 0 && (self.state == TIdle || self.state == THeld)) {
    [self.bubble orderOut:nil];
    self.bubbleUntil = nil;
  }
  if (self.state == TVoting || self.state == TArguing || self.state == TClicking) return;

  NSDictionary *found = [self scan];
  if (!found) {
    if (self.state == THeld) self.state = TIdle;
    return;
  }
  NSDictionary *choice = found[@"choice"];
  if (!choice) {
    if (self.state == THeld) self.state = TIdle;
    self.current = nil;
    [self park];
    return;
  }
  NSString *fp = [self fingerprint:choice];
  if ([self.handled containsObject:fp]) return;
  self.current = fp;
  self.choice = choice;
  NSArray<TOption *> *opts = choice[@"options"];

  if (TNeedsPerson(choice[@"question"], opts)) {
    [self.handled addObject:fp];
    self.state = THeld;
    NSRect u = opts[0].frame;
    for (int i = 0; i < 3; i++) [self move:kAgents[i] to:NSMakePoint(NSMaxX(u) + 30 + i * 26, NSMinY(u) - 14) status:@"hands off" live:NO then:nil];
    [self say:@[ @[ @"", @"This one needs you. ", @YES ], @[ @"", @"It asks for permission, so the cursors won't click it.", @NO ] ] near:NSMakePoint(NSMaxX(u) + 30, NSMinY(u) + 26) seconds:8];
    fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"Left for the person (permission prompt): %@", choice[@"question"]] UTF8String]);
    return;
  }
  [self vote:choice round:1 prior:nil];
}

- (NSString *)fingerprint:(NSDictionary *)c {
  NSMutableArray *t = [NSMutableArray arrayWithObject:c[@"question"]];
  for (TOption *o in c[@"options"]) [t addObject:o.text];
  return [t componentsJoinedByString:@"\n"];
}

// The front editor window and the choice prompt in it, if any. nil when no editor is in front.
- (NSDictionary *)scan {
  NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (front.processIdentifier == getpid()) {
    if (!self.testWindow.isVisible || !self.testWindow.isKeyWindow) { [self hidePointers]; return nil; }
    NSRect cf = self.testWindow.frame;
    self.win = NSMakeRect(cf.origin.x, PrimaryH() - NSMaxY(cf), cf.size.width, cf.size.height);
    self.pid = getpid();
    self.appName = @"Halo test";
    NSMutableArray *opts = [NSMutableArray array];
    NSString *q = @"";
    for (NSView *v in self.testWindow.contentView.subviews) {
      if ([v isKindOfClass:NSButton.class]) {
        NSButton *b = (NSButton *)v;
        NSRect sf = [self.testWindow convertRectToScreen:[b convertRect:b.bounds toView:nil]];
        TOption *o = [TOption new];
        NSString *rest = nil;
        TNumber(b.title, &rest);
        o.text = rest ?: b.title;
        o.frame = NSMakeRect(sf.origin.x, PrimaryH() - NSMaxY(sf), sf.size.width, sf.size.height);
        o.element = b;
        [opts addObject:o];
      } else if ([v isKindOfClass:NSTextField.class]) {
        q = ((NSTextField *)v).stringValue;
      }
    }
    [opts sortUsingComparator:^NSComparisonResult(TOption *a, TOption *b) { return [@(a.frame.origin.y) compare:@(b.frame.origin.y)]; }];
    return @{@"choice" : @{@"question" : q, @"options" : opts}};
  }
  if (!ACIsEditor(front.bundleIdentifier, front.localizedName)) { [self hidePointers]; return nil; }
  NSArray *eds = ACWindows(NULL);
  NSDictionary *w = nil;
  for (NSDictionary *e in eds) if ([e[@"pid"] intValue] == front.processIdentifier) { w = e; break; }
  if (!w) { [self hidePointers]; return nil; }
  self.win = [w[@"b"] rectValue];
  self.pid = front.processIdentifier;
  self.appName = front.localizedName ?: @"editor";
  if (!AXIsProcessTrusted()) return @{};

  AXUIElementRef app = AXUIElementCreateApplication(self.pid);
  AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
  AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
  AXUIElementSetMessagingTimeout(app, 0.5);
  NSMutableArray *buttons = [NSMutableArray array], *texts = [NSMutableArray array];
  CFTypeRef wins = NULL;
  if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &wins) == kAXErrorSuccess && wins && CFGetTypeID(wins) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(wins); i++) {
      NSRect f;
      AXUIElementRef aw = (AXUIElementRef)CFArrayGetValueAtIndex(wins, i);
      if (ACAXFrame(aw, &f) && NSEqualRects(NSIntegralRect(f), NSIntegralRect(self.win))) {
        int budget = 2500;
        TWalk(aw, NSInsetRect(self.win, -1, -1), 0, buttons, texts, &budget);
        break;
      }
    }
  }
  NSDictionary *c = TFindChoice(buttons, texts);
  if (wins) CFRelease(wins);  // the options keep their own elements retained
  CFRelease(app);
  return c ? @{@"choice" : c} : @{};
}

#pragma mark Voting

- (void)vote:(NSDictionary *)choice round:(int)round prior:(NSArray *)prior {
  self.state = round == 1 ? TVoting : TArguing;
  NSArray<TOption *> *opts = choice[@"options"];
  NSRect u = opts[0].frame;
  for (TOption *o in opts) u = NSUnionRect(u, o.frame);
  if (round == 1) {
    // Gather by the options while they think.
    for (int i = 0; i < 3; i++) [self move:kAgents[i] to:NSMakePoint(MIN(NSMaxX(u) + 24, NSMaxX(self.win) - 120) + i * 8, NSMinY(u) + 10 + i * 30) status:@"thinking" live:YES then:nil];
  } else {
    for (NSString *a in self.tips) [self move:a to:self.tips[a].pointValue status:@"arguing" live:YES then:nil];
  }
  NSMutableArray *optText = [NSMutableArray array];
  for (TOption *o in opts) [optText addObject:o.text];
  NSMutableDictionary *req = [@{@"question" : choice[@"question"], @"options" : optText, @"repo" : self.repo, @"app" : self.appName ?: @""} mutableCopy];
  if (prior) req[@"prior"] = prior;
  NSData *j = [NSJSONSerialization dataWithJSONObject:req options:0 error:nil];
  NSString *js = [[NSString alloc] initWithData:j encoding:NSUTF8StringEncoding];
  NSString *fp = self.current;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    char *r = fx_trio_vote(js.UTF8String);
    NSDictionary *res = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:r length:strlen(r)] options:0 error:nil];
    fx_free(r);
    dispatch_async(dispatch_get_main_queue(), ^{ [self voted:res choice:choice round:round fingerprint:fp]; });
  });
}

- (void)voted:(NSDictionary *)res choice:(NSDictionary *)choice round:(int)round fingerprint:(NSString *)fp {
  NSArray<TOption *> *opts = choice[@"options"];
  NSArray *votes = res[@"votes"];
  if (![votes isKindOfClass:NSArray.class] || !votes.count) {
    [self.handled addObject:fp];
    self.state = THeld;
    [self say:@[ @[ @"", @"No picks came back. ", @YES ], @[ @"", @"The agents' CLIs didn't answer; this one is yours.", @NO ] ] near:NSMakePoint(NSMaxX(opts[0].frame) + 30, NSMinY(opts[0].frame)) seconds:8];
    return;
  }
  // Each cursor goes onto its pick.
  NSMutableDictionary<NSNumber *, NSMutableArray *> *byPick = [NSMutableDictionary dictionary];
  int slot = 0;
  for (NSDictionary *v in votes) {
    NSString *a = v[@"agent"];
    int pick = [v[@"pick"] intValue];
    if (pick < 1 || pick > (int)opts.count) continue;
    if (!byPick[@(pick)]) byPick[@(pick)] = [NSMutableArray array];
    [byPick[@(pick)] addObject:a];
    [self move:a to:[self centerOf:opts[pick - 1] slot:slot++ % 3] status:[NSString stringWithFormat:@"picks %d", pick] live:NO then:nil];
  }
  NSNumber *top = nil;
  for (NSNumber *k in byPick) if (!top || byPick[k].count > byPick[top].count) top = k;
  BOOL unanimous = byPick.count == 1;
  BOOL majority = byPick[top].count * 2 > votes.count;

  NSMutableArray *lines = [NSMutableArray array];
  for (NSDictionary *v in votes) [lines addObject:@[ v[@"agent"], [NSString stringWithFormat:@"%@ → %@: ", AgentName(v[@"agent"]), v[@"pick"]], v[@"why"] ?: @"" ]];
  NSRect u = opts[0].frame;
  for (TOption *o in opts) u = NSUnionRect(u, o.frame);
  NSPoint near = NSMakePoint(MIN(NSMaxX(u) + 70, NSMaxX(self.win) - 370), NSMinY(u));

  if (!unanimous && round == 1) {
    // They differ: argue it out.
    NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", @"They disagree. Arguing it out…\n", @YES ]];
    for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
    [self say:b near:near seconds:0];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.2 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      if (![self.current isEqual:fp]) { self.state = TIdle; return; }
      [self vote:choice round:2 prior:votes];
    });
    return;
  }
  if (!majority) {
    [self.handled addObject:fp];
    self.state = THeld;
    NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", @"Still split three ways. You decide.\n", @YES ]];
    for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
    [self say:b near:near seconds:12];
    fx_trio_record(self.repo.UTF8String, "Split three ways; left for the person.");
    return;
  }
  int pick = top.intValue;
  NSString *clicker = [byPick[top] containsObject:@"claude"] ? @"claude" : byPick[top].firstObject;
  NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", [NSString stringWithFormat:@"%@ on %d. %@ clicks it.\n", unanimous ? @"All agree" : @"Majority", pick, AgentName(clicker)], @YES ]];
  for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
  [self say:b near:near seconds:7];
  self.state = TClicking;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.4 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    [self click:opts[pick - 1] by:clicker choice:choice fingerprint:fp];
  });
}

- (void)click:(TOption *)o by:(NSString *)agent choice:(NSDictionary *)choice fingerprint:(NSString *)fp {
  [self.handled addObject:fp];
  // Still the same prompt, still inside the editor window?
  NSDictionary *now = [self scan];
  BOOL same = now[@"choice"] && [[self fingerprint:now[@"choice"]] isEqual:fp];
  if (!same || !NSContainsRect(NSInsetRect(self.win, -1, -1), o.frame)) {
    self.state = TIdle;
    fx_trio_record(self.repo.UTF8String, "The prompt went away before the click.");
    return;
  }
  // Use the freshly read element for that option.
  TOption *live = nil;
  for (TOption *x in now[@"choice"][@"options"]) if ([x.text isEqual:o.text]) live = x;
  if (!live) live = o;
  NSPoint tip = NSMakePoint(NSMidX(live.frame) - 20, NSMidY(live.frame));
  [self move:agent to:tip status:@"clicks" live:YES then:^{
    ACTap(self.panels[agent]);
    BOOL ok;
    if ([live.element isKindOfClass:NSButton.class]) {
      [(NSButton *)live.element performClick:nil];
      ok = YES;
    } else {
      ok = AXUIElementPerformAction((__bridge AXUIElementRef)live.element, kAXPressAction) == kAXErrorSuccess;
    }
    fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"%@ clicked \"%@\"%@", AgentName(agent), live.text, ok ? @"" : @" (the press failed)"] UTF8String]);
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.0 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ self.state = TIdle; });
  }];
}

// Lines of [agent, text, bold] in the bubble; the agent's color marks its line.
- (void)say:(NSArray *)parts near:(NSPoint)cg seconds:(double)secs {
  NSMutableAttributedString *s = [NSMutableAttributedString new];
  for (NSArray *p in parts) {
    NSString *a = p[0];
    NSColor *c = NSColor.whiteColor;
    if (a.length) {
      c = ACColors(AgentColors(a)).firstObject;
      [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"● " attributes:@{NSForegroundColorAttributeName : c, NSFontAttributeName : [NSFont systemFontOfSize:12]}]];
    }
    NSFont *f = [p[2] boolValue] ? [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold] : [NSFont systemFontOfSize:12];
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:p[1] attributes:@{NSForegroundColorAttributeName : NSColor.whiteColor, NSFontAttributeName : f}]];
  }
  while (s.length && [s.string hasSuffix:@"\n"]) [s deleteCharactersInRange:NSMakeRange(s.length - 1, 1)];
  [self.bubble show:s near:cg];
  self.bubbleUntil = secs > 0 ? [NSDate dateWithTimeIntervalSinceNow:secs] : [NSDate distantFuture];
}

@end

int main(int argc, const char *argv[]) {
  @autoreleasepool {
    NSApplication *app = NSApplication.sharedApplication;
    app.activationPolicy = NSApplicationActivationPolicyAccessory;
    Trio *t = [Trio new];
    app.delegate = t;
    [app run];
  }
  return 0;
}
