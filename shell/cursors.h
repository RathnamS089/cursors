// Agent cursors: one colored pointer per working agent, drawn in click-through overlay windows
// over the code editor window that shows the file the agent is on (from fx_cursors).
// Codex white, Claude orange, Gemini Google's four colors. A ring in another agent's color
// marks cross-agent work on the same file. The overlays ignore the mouse and never take focus.
//
// Agents drive the editor (on by default): when an agent's edit lands and your editor is in
// front and you've left mouse and keyboard alone for a few seconds, the editor opens that file
// at the changed line (through its own open-file URL or command, never keystrokes) and the
// agent's pointer moves onto that line.
//
// Included once, from main.m (and from the offscreen look check). Self-contained on purpose.
#pragma once
#import <ApplicationServices/ApplicationServices.h>
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>

static NSColor *ACColor(NSString *hex) {
  unsigned v = 0;
  [[NSScanner scannerWithString:[hex stringByReplacingOccurrencesOfString:@"#" withString:@""]] scanHexInt:&v];
  return [NSColor colorWithSRGBRed:((v >> 16) & 255) / 255.0 green:((v >> 8) & 255) / 255.0 blue:(v & 255) / 255.0 alpha:1];
}

static NSArray<NSColor *> *ACColors(NSArray *hexes) {
  NSMutableArray *out = [NSMutableArray array];
  for (id h in hexes) if ([h isKindOfClass:NSString.class]) [out addObject:ACColor(h)];
  if (!out.count) [out addObject:NSColor.grayColor];
  return out;
}

// Paint a path with one color, or with Google's colors as a diagonal sweep.
// Several colors as equal pie wedges around `ctr` (use inside a clip): every color shows.
static void ACWedges(NSArray<NSColor *> *c, NSPoint ctr, CGFloat start) {
  for (NSUInteger k = 0; k < c.count; k++) {
    NSBezierPath *w = [NSBezierPath bezierPath];
    [w moveToPoint:ctr];
    CGFloat a = start + k * 360.0 / c.count;
    [w appendBezierPathWithArcWithCenter:ctr radius:60 startAngle:a endAngle:a + 360.0 / c.count];
    [w closePath];
    [c[k] setFill];
    [w fill];
  }
}

static void ACFill(NSBezierPath *p, NSArray<NSColor *> *c, CGFloat angle) {
  if (c.count == 1) {
    [c[0] setFill];
    [p fill];
  } else {
    [[[NSGradient alloc] initWithColors:c] drawInBezierPath:p angle:angle];
  }
}

// The pointer glyph, in a 38pt box (flipped, y down), tip at (9, 9): a rounded arrow with a
// notched tail and, while the agent is mid-step, three short click rays off the tip.
static const CGFloat kACTipX = 11, kACTipY = 11, kACGlyph = 38;

static NSBezierPath *ACArrow(void) {
  NSBezierPath *p = [NSBezierPath bezierPath];
  [p moveToPoint:NSMakePoint(kACTipX, kACTipY)];
  [p lineToPoint:NSMakePoint(33, 22)];
  [p lineToPoint:NSMakePoint(23, 24.6)];
  [p lineToPoint:NSMakePoint(18.4, 34)];
  [p closePath];
  p.lineJoinStyle = NSLineJoinStyleRound;
  return p;
}

@interface ACCursorView : NSView
@property(copy) NSDictionary *info;  // one entry of fx_cursors' "cursors"
+ (NSSize)sizeFor:(NSDictionary *)info;
@end

@implementation ACCursorView
- (BOOL)isFlipped { return YES; }

+ (NSString *)tagText:(NSDictionary *)i {
  NSString *who = i[@"name"] ?: @"Agent";
  NSString *model = [i[@"model"] isKindOfClass:NSString.class] ? i[@"model"] : nil;
  if (model.length) who = [who stringByAppendingFormat:@" (%@)", model.length > 18 ? [[model substringToIndex:17] stringByAppendingString:@"…"] : model];
  NSString *verb = i[@"verb"] ?: @"on";
  NSString *target = [verb isEqual:@"running in"] ? (i[@"folder"] ?: i[@"file"] ?: @"")
                     : ([i[@"line"] isKindOfClass:NSNumber.class] ? [NSString stringWithFormat:@"%@:%@", i[@"file"] ?: @"", i[@"line"]] : (i[@"file"] ?: @""));
  NSString *t = target.length ? [NSString stringWithFormat:@"%@ · %@ %@", who, verb, target]
                              : [NSString stringWithFormat:@"%@ · %@", who, verb];
  NSMutableArray *with = [NSMutableArray array];
  for (NSDictionary *w in i[@"with"]) if (w[@"name"]) [with addObject:w[@"name"]];
  if (with.count) t = [t stringByAppendingFormat:@"  + %@", [with componentsJoinedByString:@", "]];
  return t;
}

+ (NSDictionary *)tagAttrs:(NSDictionary *)i {
  // Dark text on a white (Codex-first) pill.
  BOOL dark = [i[@"dark"] isKindOfClass:NSNumber.class] ? [i[@"dark"] boolValue] : [i[@"agent"] isEqual:@"codex"];
  NSShadow *sh = [[NSShadow alloc] init];
  sh.shadowColor = [NSColor colorWithWhite:0 alpha:dark ? 0 : 0.35];
  sh.shadowBlurRadius = 1.5;
  sh.shadowOffset = NSMakeSize(0, -0.5);
  return @{NSFontAttributeName : [NSFont systemFontOfSize:11 weight:NSFontWeightSemibold],
           NSForegroundColorAttributeName : dark ? [NSColor colorWithWhite:0.08 alpha:1] : NSColor.whiteColor,
           NSShadowAttributeName : sh};
}

+ (NSDictionary *)badgeAttrs:(NSDictionary *)i {
  BOOL dark = [i[@"dark"] isKindOfClass:NSNumber.class] ? [i[@"dark"] boolValue] : [i[@"agent"] isEqual:@"codex"];
  return @{NSFontAttributeName : [NSFont monospacedDigitSystemFontOfSize:10 weight:NSFontWeightBold],
           NSForegroundColorAttributeName : dark ? [NSColor colorWithWhite:0.1 alpha:1] : NSColor.whiteColor};
}

+ (NSSize)sizeFor:(NSDictionary *)i {
  NSSize ts = [[self tagText:i] sizeWithAttributes:[self tagAttrs:i]];
  CGFloat extra = 0;
  NSString *badge = [i[@"badge"] isKindOfClass:NSString.class] ? i[@"badge"] : nil;
  if (badge.length) {
    NSSize bs = [badge sizeWithAttributes:[self badgeAttrs:i]];
    extra = ceil(bs.width) + 16;
  }
  return NSMakeSize(MAX(kACGlyph, 24 + ceil(ts.width) + extra + 18 + 4), kACGlyph + 22 + 4);
}

static void ACDrawCrown(void) {
  [NSGraphicsContext saveGraphicsState];
  NSAffineTransform *tx = [NSAffineTransform transform];
  [tx translateXBy:26.0 yBy:10.5];
  [tx rotateByDegrees:24.0];
  [tx concat];

  NSBezierPath *crown = [NSBezierPath bezierPath];
  [crown moveToPoint:NSMakePoint(-6.2, 3.8)];
  [crown lineToPoint:NSMakePoint(-7.2, -2.8)];
  [crown lineToPoint:NSMakePoint(-2.8, 0.2)];
  [crown lineToPoint:NSMakePoint(0.0, -4.4)];
  [crown lineToPoint:NSMakePoint(2.8, 0.2)];
  [crown lineToPoint:NSMakePoint(7.2, -2.8)];
  [crown lineToPoint:NSMakePoint(6.2, 3.8)];
  [crown closePath];
  crown.lineJoinStyle = NSLineJoinStyleRound;

  crown.lineWidth = 2.6;
  [[NSColor colorWithWhite:0 alpha:0.55] setStroke];
  [crown stroke];

  NSGradient *gold = [[NSGradient alloc] initWithStartingColor:ACColor(@"#FFE266") endingColor:ACColor(@"#F0A500")];
  [gold drawInBezierPath:crown angle:90];
  crown.lineWidth = 0.8;
  [ACColor(@"#9A6200") setStroke];
  [crown stroke];

  // Small pearls on the three tips.
  [ACColor(@"#FFF5B8") setFill];
  NSPoint tips[3] = {NSMakePoint(-7.2, -3.2), NSMakePoint(0.0, -4.9), NSMakePoint(7.2, -3.2)};
  for (int k = 0; k < 3; k++) {
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(tips[k].x - 1.1, tips[k].y - 1.1, 2.2, 2.2)] fill];
  }
  [NSGraphicsContext restoreGraphicsState];
}

- (void)drawRect:(NSRect)r {
  NSDictionary *i = self.info;
  if (!i) return;
  NSArray<NSColor *> *c = ACColors(i[@"colors"]);
  BOOL live = [i[@"live"] boolValue];
  BOOL gem = c.count > 1;

  // Click rays while the agent is mid-step: left, up-left, up.
  if (live) {
    CGFloat dirs[3][2] = {{-1, 0.08}, {-0.68, -0.73}, {0.08, -1}};
    for (int k = 0; k < 3; k++) {
      NSBezierPath *ray = [NSBezierPath bezierPath];
      [ray moveToPoint:NSMakePoint(kACTipX + dirs[k][0] * 4.5, kACTipY + dirs[k][1] * 4.5)];
      [ray lineToPoint:NSMakePoint(kACTipX + dirs[k][0] * 10, kACTipY + dirs[k][1] * 10)];
      ray.lineCapStyle = NSLineCapStyleRound;
      ray.lineWidth = 3.4;
      [[NSColor colorWithWhite:0 alpha:0.45] setStroke];
      [ray stroke];
      ray.lineWidth = 2;
      [(gem ? c[k % c.count] : c[0]) setStroke];
      [ray stroke];
    }
  }

  // The arrow: dark halo for contrast on any theme, then (cross-agent work) an outline in each
  // other agent's color, then the fill, stroked in the same paint so the corners come out round.
  NSBezierPath *arrow = ACArrow();
  NSArray *with = i[@"with"];
  CGFloat edge = 4.5 + 6 * with.count;
  arrow.lineWidth = edge + 1.5;
  [[NSColor colorWithWhite:0 alpha:0.55] setStroke];
  [arrow stroke];
  for (NSInteger k = (NSInteger)with.count - 1; k >= 0; k--) {
    NSArray<NSColor *> *wc = ACColors(with[k][@"colors"]);
    CGFloat lw = 4.5 + 6 * (k + 1);
    [NSGraphicsContext saveGraphicsState];
    CGContextRef cg = NSGraphicsContext.currentContext.CGContext;
    CGContextSetLineWidth(cg, lw);
    CGContextSetLineJoin(cg, kCGLineJoinRound);
    CGContextAddPath(cg, arrow.CGPath);
    CGContextReplacePathWithStrokedPath(cg);
    CGContextAddPath(cg, arrow.CGPath);
    CGContextClip(cg);
    if (wc.count == 1) { [wc[0] setFill]; NSRectFill(self.bounds); }
    else ACWedges(wc, NSMakePoint(21, 22), 200);
    [NSGraphicsContext restoreGraphicsState];
    // a thin dark line between the rings keeps them apart
    NSBezierPath *gap = [arrow copy];
    gap.lineWidth = lw - 6 + 1;
    [[NSColor colorWithWhite:0 alpha:0.45] setStroke];
    [gap stroke];
  }
  if (gem) {
    NSBezierPath *fat = [arrow copy];
    [NSGraphicsContext saveGraphicsState];
    // Round the gemini corners by filling the outline of a 2.5pt stroke too.
    CGContextRef cg = NSGraphicsContext.currentContext.CGContext;
    CGContextSetLineWidth(cg, 2.5);
    CGContextSetLineJoin(cg, kCGLineJoinRound);
    CGContextAddPath(cg, fat.CGPath);
    CGContextReplacePathWithStrokedPath(cg);
    CGContextAddPath(cg, fat.CGPath);
    CGContextClip(cg);
    ACWedges(c, NSMakePoint(21, 22), 200);
    [NSGraphicsContext restoreGraphicsState];
  } else {
    arrow.lineWidth = 2.5;
    [c[0] set];
    [arrow fill];
    [arrow stroke];
  }

  if ([i[@"winner"] boolValue]) ACDrawCrown();

  // Name tag under the tail: "Claude · #2 [2/3]" or "Claude · editing api.ts  + Gemini".
  NSString *text = [ACCursorView tagText:i];
  NSDictionary *at = [ACCursorView tagAttrs:i];
  NSSize ts = [text sizeWithAttributes:at];
  NSString *badge = [i[@"badge"] isKindOfClass:NSString.class] ? i[@"badge"] : nil;
  NSDictionary *bat = badge.length ? [ACCursorView badgeAttrs:i] : nil;
  NSSize bs = badge.length ? [badge sizeWithAttributes:bat] : NSZeroSize;
  CGFloat badgeW = badge.length ? ceil(bs.width) + 10 : 0;
  CGFloat extra = badge.length ? badgeW + 6 : 0;
  NSRect pill = NSMakeRect(24, kACGlyph - 2, ceil(ts.width) + extra + 18, 22);
  NSBezierPath *pp = [NSBezierPath bezierPathWithRoundedRect:pill xRadius:11 yRadius:11];
  ACFill(pp, c, 0);
  pp.lineWidth = [i[@"winner"] boolValue] ? 1.4 : 1;
  [([i[@"winner"] boolValue] ? [ACColor(@"#FFE266") colorWithAlphaComponent:0.85] : [NSColor colorWithWhite:0 alpha:0.25]) setStroke];
  [pp stroke];
  [text drawAtPoint:NSMakePoint(pill.origin.x + 9, pill.origin.y + (22 - ts.height) / 2) withAttributes:at];
  if (badge.length) {
    BOOL dark = [i[@"dark"] isKindOfClass:NSNumber.class] ? [i[@"dark"] boolValue] : [i[@"agent"] isEqual:@"codex"];
    NSRect br = NSMakeRect(NSMaxX(pill) - badgeW - 5, pill.origin.y + 3, badgeW, 16);
    NSBezierPath *bp = [NSBezierPath bezierPathWithRoundedRect:br xRadius:8 yRadius:8];
    [[NSColor colorWithWhite:0 alpha:dark ? 0.12 : 0.24] setFill];
    [bp fill];
    [badge drawAtPoint:NSMakePoint(br.origin.x + (badgeW - bs.width) / 2, br.origin.y + (16 - bs.height) / 2) withAttributes:bat];
  }
}
@end

#pragma mark - Placing the pointers

// Strictly code editors only (cursors stay inside code editors and never monitor other apps/tabs).
// Supports VS Code, standalone Antigravity IDE, JetBrains IDEs, Zed, Cursor, Grok IDE, Windsurf,
// Xcode, Sublime, Nova, etc. Explicitly excludes standalone chat apps (Antigravity App 2.x, Grok chat).
static BOOL ACIsAntigravityChatBundleURL(NSURL *bundleURL) {
  if (!bundleURL.path.length) return NO;
  NSFileManager *fm = NSFileManager.defaultManager;
  NSString *res = [bundleURL.path stringByAppendingPathComponent:@"Contents/Resources"];
  BOOL hasVSCodeProduct = [fm fileExistsAtPath:[res stringByAppendingPathComponent:@"app/product.json"]];
  BOOL hasDesktopAsar = [fm fileExistsAtPath:[res stringByAppendingPathComponent:@"app.asar"]];
  return hasDesktopAsar && !hasVSCodeProduct;
}

static BOOL ACIsEditor(NSString *bundle, NSString *name) {
  static NSArray *bundles, *names;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    bundles = @[ @"com.microsoft.VSCode", @"com.microsoft.VSCodeInsiders", @"com.vscodium",
                 @"com.todesktop.230313mzl4w4u92", @"com.cursor.Cursor",
                 @"com.exafunction.windsurf", @"dev.zed.Zed", @"dev.zed.Zed-Preview",
                 @"com.apple.dt.Xcode", @"com.google.antigravity", @"com.google.android.studio",
                 @"com.sublimetext.4", @"com.sublimetext.3", @"com.panic.Nova",
                 @"com.jetbrains.", @"ai.x.grok.ide", @"com.xai.grok.ide", @"com.grok.ide",
                 @"com.trae.app", @"dev.kiro.", @"com.voideditor." ];
    names = @[ @"Code", @"Code - Insiders", @"Visual Studio Code", @"VSCodium", @"Cursor",
               @"Windsurf", @"Zed", @"Zed Preview", @"Xcode", @"Antigravity", @"Sublime Text", @"Nova",
               @"Grok IDE", @"Grok Code", @"Trae", @"Kiro", @"Void",
               @"IntelliJ IDEA", @"IntelliJ IDEA CE", @"PyCharm", @"PyCharm CE", @"WebStorm", @"GoLand",
               @"RustRover", @"CLion", @"PhpStorm", @"RubyMine", @"Rider", @"DataGrip", @"DataSpell",
               @"Aqua", @"Android Studio", @"Fleet", @"JetBrains Fleet" ];
  });
  NSString *b = bundle ?: @"";
  NSString *n = name ?: @"";
  for (NSString *prefix in bundles) if ([b hasPrefix:prefix]) return YES;
  if ([names containsObject:n]) return YES;
  NSString *nl = n.lowercaseString;
  NSString *bl = b.lowercaseString;
  if ([nl containsString:@"grok"] && ([nl containsString:@"ide"] || [nl containsString:@"code"] || [bl containsString:@"ide"] || [bl containsString:@"code"])) return YES;
  if ([nl containsString:@"jetbrains"] || [nl containsString:@"intellij"] || [nl containsString:@"pycharm"] ||
      [nl containsString:@"webstorm"] || [nl containsString:@"rustrover"] || [nl containsString:@"goland"] ||
      [nl containsString:@"clion"] || [nl containsString:@"phpstorm"] || [nl containsString:@"rubymine"] ||
      [nl containsString:@"datagrip"] || [nl containsString:@"android studio"]) return YES;
  return NO;
}

// Runtime editor check using the running app's bundle URL so desktop chat apps (like Antigravity App 2.x)
// never receive IDE cursors while standalone code IDEs (VS Code, Insiders, Cursor, Antigravity IDE, JetBrains, Zed) do.
static BOOL ACIsEditorApp(NSRunningApplication *app) {
  if (!app) return NO;
  NSString *b = app.bundleIdentifier ?: @"";
  NSString *n = app.localizedName ?: @"";
  if (!ACIsEditor(b, n)) return NO;
  if ([b isEqual:@"com.google.antigravity"] || [n isEqual:@"Antigravity"]) {
    if (ACIsAntigravityChatBundleURL(app.bundleURL)) return NO;
  }
  return YES;
}

// Terminal apps where Claude Code or Codex run interactively.
static BOOL ACIsTerminal(NSString *bundle, NSString *name) {
  static NSArray *bundles, *names;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    bundles = @[ @"com.apple.Terminal", @"com.googlecode.iterm2", @"com.mitchellh.ghostty",
                 @"dev.warp.Warp-Stable", @"dev.warp.Warp", @"com.github.wez.wezterm",
                 @"org.alacritty", @"net.kovidgoyal.kitty", @"co.zeit.hyper", @"com.raphaelamorim.rio" ];
    names = @[ @"Terminal", @"iTerm2", @"iTerm", @"Ghostty", @"Warp", @"WezTerm", @"Alacritty", @"kitty", @"Kitty", @"Hyper", @"Rio" ];
  });
  for (NSString *b in bundles) if ([bundle hasPrefix:b]) return YES;
  return [names containsObject:name ?: @""];
}

// Where one pointer goes: the frontmost editor window whose title names its file (or, failing
// that, its project folder), at a slot in the editor area. Hidden when another window covers it.
@interface ACCursors : NSObject
@property(strong) NSMutableDictionary<NSString *, NSPanel *> *panels;
@property BOOL follow;                        // agents drive the editor
@property(strong) NSMutableSet *jumped;       // "agent|path|changed_at" already shown
@property(strong) NSDate *lastJump;
@property(copy) NSString *caretAgent;         // whose pointer rides the editor's caret
@property pid_t caretPid;
@property(strong) NSMutableDictionary *tour;  // agent -> { tip, until, idx }: what it's touching
@property(strong) NSArray *axCache;           // the editor's touchable elements
@property pid_t axPid;
@property(strong) NSDate *axAt;
- (void)apply:(NSArray *)cursors;
- (void)hideAll;
@end

@implementation ACCursors
- (instancetype)init {
  if ((self = [super init])) {
    self.panels = [NSMutableDictionary dictionary];
    self.jumped = [NSMutableSet set];
    self.follow = YES;
  }
  return self;
}

- (NSPanel *)panelFor:(NSString *)agent {
  NSPanel *p = self.panels[agent];
  if (p) return p;
  p = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, 40, 40)
                                 styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                                   backing:NSBackingStoreBuffered
                                     defer:YES];
  p.opaque = NO;
  p.backgroundColor = NSColor.clearColor;
  p.hasShadow = NO;
  p.ignoresMouseEvents = YES;
  p.level = NSStatusWindowLevel;
  p.hidesOnDeactivate = NO;
  p.releasedWhenClosed = NO;
  p.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorFullScreenAuxiliary |
                         NSWindowCollectionBehaviorIgnoresCycle;
  p.contentView = [[ACCursorView alloc] initWithFrame:NSMakeRect(0, 0, 40, 40)];
  self.panels[agent] = p;
  return p;
}

- (void)hideAll {
  for (NSPanel *p in self.panels.allValues) [p orderOut:nil];
}

// Editor windows on screen, front to back: { bounds (CG, top-left origin), title, pid }.
// Also returns every normal window, for the "is it covered" check.
static NSArray *ACWindows(NSArray **allOut) {
  NSMutableArray *eds = [NSMutableArray array], *all = [NSMutableArray array];
  CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
  pid_t me = NSProcessInfo.processInfo.processIdentifier;
  for (NSDictionary *w in (__bridge NSArray *)list) {
    if ([w[(id)kCGWindowLayer] intValue] != 0) continue;
    pid_t pid = [w[(id)kCGWindowOwnerPID] intValue];
    if (pid == me) continue;
    CGRect b;
    if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(id)kCGWindowBounds], &b) || b.size.width < 200) continue;
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    NSDictionary *e = @{@"b" : [NSValue valueWithRect:NSRectFromCGRect(b)], @"pid" : @(pid), @"bundle" : app.bundleIdentifier ?: @"",
                        @"title" : [w[(id)kCGWindowName] isKindOfClass:NSString.class] ? w[(id)kCGWindowName] : @""};
    [all addObject:e];
    if (app ? ACIsEditorApp(app) : ACIsEditor(nil, w[(id)kCGWindowOwnerName])) [eds addObject:e];
  }
  if (list) CFRelease(list);
  if (allOut) *allOut = all;
  return eds;
}

static BOOL ACTitleHas(NSString *title, NSString *word) {
  return word.length && [title rangeOfString:word options:NSCaseInsensitiveSearch].location != NSNotFound;
}

// Open `path` at `line` in the editor app `bundle`, through the editor's own way of opening a
// file at a line. Supports VS Code, Antigravity, Cursor, Zed, Windsurf, Grok IDE, JetBrains IDEs,
// Xcode, and Sublime Text. NO when that editor has none (the pointer still shows).
static BOOL ACReveal(NSString *bundle, NSString *path, long line) {
  if (!bundle.length || !path.length) return NO;
  if (line < 1) line = 1;
  NSDictionary *schemes = @{@"com.microsoft.VSCode" : @"vscode",
                            @"com.microsoft.VSCodeInsiders" : @"vscode-insiders",
                            @"com.vscodium" : @"vscodium",
                            @"com.todesktop.230313mzl4w4u92" : @"cursor",
                            @"com.cursor.Cursor" : @"cursor",
                            @"com.exafunction.windsurf" : @"windsurf",
                            @"com.google.antigravity" : @"antigravity",
                            @"dev.zed.Zed" : @"zed",
                            @"dev.zed.Zed-Preview" : @"zed",
                            @"ai.x.grok" : @"grok",
                            @"com.xai.grok" : @"grok",
                            @"com.trae.app" : @"trae"};
  NSString *scheme = schemes[bundle];
  if (!scheme && [bundle.lowercaseString containsString:@"grok"]) scheme = @"grok";
  NSString *enc = [path stringByAddingPercentEncodingWithAllowedCharacters:NSCharacterSet.URLPathAllowedCharacterSet];
  if (scheme && enc) {
    NSURL *u = [NSURL URLWithString:[NSString stringWithFormat:@"%@://file%@:%ld:1", scheme, enc, line]];
    NSURL *app = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:bundle];
    if (u && app) {
      NSWorkspaceOpenConfiguration *cfg = [NSWorkspaceOpenConfiguration configuration];
      cfg.activates = NO;
      [NSWorkspace.sharedWorkspace openURLs:@[ u ] withApplicationAtURL:app configuration:cfg completionHandler:nil];
      return YES;
    }
  }
  NSString *tool = nil;
  NSArray *args = nil;
  if ([bundle isEqual:@"com.apple.dt.Xcode"]) {
    tool = @"/usr/bin/xed";
    args = @[ @"-l", [NSString stringWithFormat:@"%ld", line], path ];
  } else if ([bundle hasPrefix:@"com.sublimetext"]) {
    NSURL *app = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:bundle];
    tool = [app.path stringByAppendingPathComponent:@"Contents/SharedSupport/bin/subl"];
    args = @[ [NSString stringWithFormat:@"%@:%ld", path, line] ];
  } else if ([bundle hasPrefix:@"com.jetbrains."] || [bundle isEqual:@"com.google.android.studio"]) {
    // JetBrains IDEs accept `--line <N> <path>` on their main bundle executable and open in the running window.
    NSURL *appURL = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:bundle];
    NSBundle *jb = appURL ? [NSBundle bundleWithURL:appURL] : nil;
    if (jb.executablePath.length) {
      tool = jb.executablePath;
      args = @[ @"--line", [NSString stringWithFormat:@"%ld", line], path ];
    }
  }
  if (!tool || ![NSFileManager.defaultManager isExecutableFileAtPath:tool]) return NO;
  NSTask *t = [[NSTask alloc] init];
  t.executableURL = [NSURL fileURLWithPath:tool];
  t.arguments = args;
  t.standardOutput = t.standardError = NSFileHandle.fileHandleWithNullDevice;
  return [t launchAndReturnError:nil];
}

// Open a native side-by-side red/green Diff tab inside the frontmost IDE (VS Code, Cursor, Antigravity,
// Windsurf, VSCodium, Grok IDE, JetBrains IDEs) so the user can actively view every change live.
// Falls back cleanly to ACReveal(bundle, afterPath, line) on editors without a diff CLI (Zed, Xcode, Sublime).
static BOOL ACOpenDiff(NSString *bundle, NSString *beforePath, NSString *afterPath, long line) {
  if (!bundle.length || !afterPath.length) return NO;
  NSFileManager *fm = NSFileManager.defaultManager;
  if (!beforePath.length || ![fm fileExistsAtPath:beforePath] || ![fm fileExistsAtPath:afterPath]) {
    return ACReveal(bundle, afterPath, line);
  }
  NSURL *appURL = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:bundle];
  NSString *tool = nil;
  NSArray<NSString *> *args = nil;

  if ([bundle hasPrefix:@"com.jetbrains."] || [bundle isEqual:@"com.google.android.studio"]) {
    NSBundle *jb = appURL ? [NSBundle bundleWithURL:appURL] : nil;
    if (jb.executablePath.length && [fm isExecutableFileAtPath:jb.executablePath]) {
      tool = jb.executablePath;
      args = @[ @"diff", beforePath, afterPath ];
    }
  } else if (appURL) {
    NSString *binDir = [appURL.path stringByAppendingPathComponent:@"Contents/Resources/app/bin"];
    NSArray<NSString *> *candidates = @[ @"code", @"code-insiders", @"codium", @"cursor", @"windsurf", @"antigravity", @"grok", @"trae" ];
    for (NSString *c in candidates) {
      NSString *p = [binDir stringByAppendingPathComponent:c];
      if ([fm isExecutableFileAtPath:p]) {
        tool = p;
        args = @[ @"--reuse-window", @"--diff", beforePath, afterPath ];
        break;
      }
    }
  }
  if (tool && args) {
    NSTask *t = [[NSTask alloc] init];
    t.executableURL = [NSURL fileURLWithPath:tool];
    t.arguments = args;
    t.standardOutput = t.standardError = NSFileHandle.fileHandleWithNullDevice;
    if ([t launchAndReturnError:nil]) return YES;
  }
  return ACReveal(bundle, afterPath, line);
}

// The editor's text caret on screen (top-left origin), when macOS lets Halo read it.
static BOOL ACCaret(pid_t pid, NSRect *out) {
  if (!AXIsProcessTrusted()) return NO;
  AXUIElementRef app = AXUIElementCreateApplication(pid);
  CFTypeRef focused = NULL, range = NULL, bounds = NULL;
  BOOL ok = NO;
  if (AXUIElementCopyAttributeValue(app, kAXFocusedUIElementAttribute, &focused) == kAXErrorSuccess && focused &&
      AXUIElementCopyAttributeValue(focused, kAXSelectedTextRangeAttribute, &range) == kAXErrorSuccess && range &&
      AXUIElementCopyParameterizedAttributeValue(focused, kAXBoundsForRangeParameterizedAttribute, range, &bounds) == kAXErrorSuccess &&
      bounds) {
    CGRect r;
    if (AXValueGetValue(bounds, kAXValueTypeCGRect, &r) && r.size.height > 0 && r.size.height < 80) {
      *out = NSRectFromCGRect(r);
      ok = YES;
    }
  }
  if (bounds) CFRelease(bounds);
  if (range) CFRelease(range);
  if (focused) CFRelease(focused);
  CFRelease(app);
  return ok;
}

// Seconds since your last key press, click or mouse move.
static double ACIdle(void) {
  return CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateCombinedSessionState, kCGAnyInputEventType);
}


// ---------------------------------------------------------------- Touching the editor
// The editor's own controls, read with Accessibility the way Freefall's AX.swift does: buttons,
// tabs, file rows, text. Each agent's pointer moves from one to the next while it works and taps
// each one, so the three of them visibly move round the IDE instead of sitting in a slot.

static NSString *ACAXString(AXUIElementRef e, CFStringRef attr) {
  CFTypeRef v = NULL;
  NSString *s = nil;
  if (AXUIElementCopyAttributeValue(e, attr, &v) == kAXErrorSuccess && v && CFGetTypeID(v) == CFStringGetTypeID())
    s = [(__bridge NSString *)v copy];
  if (v) CFRelease(v);
  return s;
}

static BOOL ACAXFrame(AXUIElementRef e, NSRect *out) {
  CFTypeRef pos = NULL, size = NULL;
  BOOL ok = NO;
  if (AXUIElementCopyAttributeValue(e, kAXPositionAttribute, &pos) == kAXErrorSuccess && pos &&
      AXUIElementCopyAttributeValue(e, kAXSizeAttribute, &size) == kAXErrorSuccess && size) {
    CGPoint p; CGSize z;
    if (AXValueGetValue(pos, kAXValueTypeCGPoint, &p) && AXValueGetValue(size, kAXValueTypeCGSize, &z)) {
      *out = NSMakeRect(p.x, p.y, z.width, z.height);
      ok = YES;
    }
  }
  if (pos) CFRelease(pos);
  if (size) CFRelease(size);
  return ok;
}

static void ACAXWalk(AXUIElementRef e, NSRect win, int depth, NSMutableArray *out) {
  if (depth > 40 || out.count > 600) return;
  NSString *role = ACAXString(e, kAXRoleAttribute) ?: @"";
  static NSSet *touchable;
  if (!touchable) touchable = [NSSet setWithArray:@[ @"AXButton", @"AXRadioButton", @"AXTab", @"AXRow", @"AXStaticText", @"AXCheckBox",
                                                    @"AXPopUpButton", @"AXMenuButton", @"AXLink", @"AXTextArea", @"AXTextField", @"AXCell" ]];
  if ([touchable containsObject:role]) {
    NSRect f;
    if (ACAXFrame(e, &f) && f.size.width >= 8 && f.size.height >= 8 && f.size.height < 400 && NSContainsRect(win, f)) {
      NSString *t = ACAXString(e, kAXTitleAttribute);
      if (!t.length) t = ACAXString(e, kAXDescriptionAttribute);
      if (!t.length && ![role isEqual:@"AXTextArea"]) t = ACAXString(e, kAXValueAttribute);
      [out addObject:@{@"f" : [NSValue valueWithRect:f], @"role" : role, @"t" : t ?: @""}];
    }
  }
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    CFArrayRef a = kids;
    for (CFIndex i = 0; i < CFArrayGetCount(a) && i < 200; i++) ACAXWalk((AXUIElementRef)CFArrayGetValueAtIndex(a, i), win, depth + 1, out);
  }
  if (kids) CFRelease(kids);
}

static NSArray *ACAXElements(pid_t pid, NSRect win) {
  if (!AXIsProcessTrusted()) return @[];
  AXUIElementRef app = AXUIElementCreateApplication(pid);
  // Electron editors (VS Code, Cursor, Antigravity) only build their tree when asked.
  AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
  AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
  NSMutableArray *out = [NSMutableArray array];
  CFTypeRef wins = NULL;
  if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &wins) == kAXErrorSuccess && wins && CFGetTypeID(wins) == CFArrayGetTypeID()) {
    CFArrayRef a = wins;
    for (CFIndex i = 0; i < CFArrayGetCount(a); i++) {
      NSRect f;
      AXUIElementRef w = (AXUIElementRef)CFArrayGetValueAtIndex(a, i);
      if (ACAXFrame(w, &f) && NSEqualRects(NSIntegralRect(f), NSIntegralRect(win))) { ACAXWalk(w, NSInsetRect(win, -1, -1), 0, out); break; }
    }
  }
  if (wins) CFRelease(wins);
  CFRelease(app);
  return out;
}

// A tap: a ring that grows and fades at the pointer's tip (double golden ring for the winner).
static void ACTap(NSPanel *p) {
  NSView *v = p.contentView;
  v.wantsLayer = YES;
  NSDictionary *info = ((ACCursorView *)v).info;
  BOOL winner = [info[@"winner"] boolValue];
  NSArray *cols = ACColors(info[@"colors"]);
  NSColor *rc = cols.firstObject ?: NSColor.whiteColor;
  CGPoint c = CGPointMake(kACTipX, v.bounds.size.height - kACTipY);
  int count = winner ? 2 : 1;
  for (int k = 0; k < count; k++) {
    CAShapeLayer *ring = [CAShapeLayer layer];
    CGFloat r = k == 0 ? 9 : 11;
    ring.frame = CGRectMake(c.x - r, c.y - r, 2 * r, 2 * r);
    CGPathRef path = CGPathCreateWithEllipseInRect(CGRectMake(0, 0, 2 * r, 2 * r), NULL);
    ring.path = path;
    CGPathRelease(path);
    ring.fillColor = NSColor.clearColor.CGColor;
    ring.strokeColor = (k == 0 ? rc : ACColor(@"#FFE266")).CGColor;
    ring.lineWidth = k == 0 ? 2.5 : 2.0;
    [v.layer addSublayer:ring];
    CABasicAnimation *g = [CABasicAnimation animationWithKeyPath:@"transform.scale"];
    g.fromValue = @0.3; g.toValue = k == 0 ? @1.15 : @1.55;
    CABasicAnimation *f = [CABasicAnimation animationWithKeyPath:@"opacity"];
    f.fromValue = @1; f.toValue = @0;
    CAAnimationGroup *grp = [CAAnimationGroup animation];
    grp.animations = @[ g, f ];
    grp.duration = k == 0 ? 0.5 : 0.65;
    if (k == 1) grp.beginTime = CACurrentMediaTime() + 0.08;
    ring.opacity = 0;
    [ring addAnimation:grp forKey:@"tap"];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.85 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ [ring removeFromSuperlayer]; });
  }
}

// Where an agent's pointer goes next: each agent on its own clock and its own random walk inside
// the editor window. Mostly the editor's real controls; now and then a free spot in the text.
// Things named after its file (its tab, its row in the file tree) it really presses, through
// Accessibility (AXPress, which opens the file without moving your mouse). Nothing else is pressed:
// a random press in an IDE can close, archive or delete things.
- (NSValue *)touchFor:(NSDictionary *)c agent:(NSString *)agent window:(NSDictionary *)win order:(int)order {
  pid_t pid = [win[@"pid"] intValue];
  NSRect b = [win[@"b"] rectValue];
  if (pid != self.axPid || !self.axAt || -self.axAt.timeIntervalSinceNow > 3) {
    self.axCache = ACAXElements(pid, b);
    self.axPid = pid;
    self.axAt = [NSDate date];
  }
  if (!self.tour) self.tour = [NSMutableDictionary dictionary];
  NSDictionary *t = self.tour[agent];
  if (t && [t[@"until"] timeIntervalSinceNow] > 0) return t[@"tip"];
  NSArray *els = self.axCache;
  NSString *file = [c[@"file"] isKindOfClass:NSString.class] ? c[@"file"] : @"";
  NSMutableArray *mine = [NSMutableArray array];
  if (file.length)
    for (NSDictionary *e in els) if ([e[@"t"] rangeOfString:file options:NSCaseInsensitiveSearch].location != NSNotFound) [mine addObject:e];
  NSPoint tip;
  uint32_t roll = arc4random_uniform(100);
  if (mine.count && roll < 30) {
    NSDictionary *pick = mine[arc4random_uniform((uint32_t)mine.count)];
    NSRect f = [pick[@"f"] rectValue];
    tip = NSMakePoint(NSMidX(f), NSMidY(f));
    // A real press, only on its own file, only when you're hands-off and the editor is in front.
    if (ACIdle() > 2 && NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == pid) {
      AXUIElementRef app = AXUIElementCreateApplication(pid);
      AXUIElementRef hit = NULL;
      if (AXUIElementCopyElementAtPosition(app, tip.x, tip.y, &hit) == kAXErrorSuccess && hit) {
        AXUIElementPerformAction(hit, kAXPressAction);
        CFRelease(hit);
      }
      CFRelease(app);
    }
  } else if (els.count && roll < 80) {
    NSRect f = [els[arc4random_uniform((uint32_t)els.count)][@"f"] rectValue];
    tip = NSMakePoint(f.origin.x + arc4random_uniform((uint32_t)MAX(1, f.size.width)), NSMidY(f));
  } else {
    tip = NSMakePoint(b.origin.x + 40 + arc4random_uniform((uint32_t)MAX(1, b.size.width - 120)),
                      b.origin.y + 60 + arc4random_uniform((uint32_t)MAX(1, b.size.height - 140)));
  }
  double stay = 0.6 + arc4random_uniform(1400) / 1000.0;  // each agent its own rhythm
  NSValue *v = [NSValue valueWithPoint:tip];
  self.tour[agent] = @{@"tip" : v, @"until" : [NSDate dateWithTimeIntervalSinceNow:stay]};
  return v;
}

// Agents drive the editor: the freshest new edit whose editor is in front, at most every 2 s,
// and only after you've been hands-off for 3 s.
- (void)maybeJump:(NSDictionary *)c window:(NSDictionary *)win {
  if (!self.follow || ![c[@"changed_at"] isKindOfClass:NSNumber.class] || ![c[@"line"] isKindOfClass:NSNumber.class]) return;
  NSString *key = [NSString stringWithFormat:@"%@|%@|%@", c[@"agent"], c[@"path"], c[@"changed_at"]];
  if ([self.jumped containsObject:key]) return;
  if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != [win[@"pid"] intValue]) return;
  BOOL writing = [c[@"verb"] isEqual:@"writing"];
  if (ACIdle() < (writing ? 1 : 3) || (self.lastJump && -self.lastJump.timeIntervalSinceNow < (writing ? 0.7 : 2))) return;
  [self.jumped addObject:key];
  if (self.jumped.count > 500) [self.jumped removeAllObjects];
  if (ACReveal(win[@"bundle"], c[@"path"], [c[@"line"] longValue])) {
    self.lastJump = [NSDate date];
    self.caretAgent = c[@"agent"];
    self.caretPid = [win[@"pid"] intValue];
  }
}

- (void)apply:(NSArray *)cursors {
  NSArray *all = nil;
  NSArray *eds = ACWindows(&all);
  CGFloat primaryH = NSScreen.screens.firstObject.frame.size.height;
  NSMutableSet *shown = [NSMutableSet set];
  NSMutableDictionary<NSValue *, NSNumber *> *slots = [NSMutableDictionary dictionary];

  for (NSDictionary *c in cursors) {
    NSString *agent = c[@"agent"];
    if (![agent isKindOfClass:NSString.class]) continue;
    BOOL dir = [c[@"verb"] isEqual:@"running in"];
    NSDictionary *win = nil;
    if (!dir) for (NSDictionary *e in eds) if (ACTitleHas(e[@"title"], c[@"file"])) { win = e; break; }
    if (!win) for (NSDictionary *e in eds) if (ACTitleHas(e[@"title"], c[@"folder"])) { win = e; break; }
    // Some editors (Antigravity) title the window after a conversation, not the file: then the
    // pointer goes on the frontmost editor window, if an editor is the app in front.
    if (!win)
      for (NSDictionary *e in eds)
        if ([e[@"pid"] intValue] == NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier) { win = e; break; }
    if (!win) continue;

    NSRect b = [win[@"b"] rectValue];  // top-left origin
    int slot = [slots[win[@"b"]] intValue];
    slots[win[@"b"]] = @(slot + 1);
    NSPoint tipCG = NSMakePoint(b.origin.x + b.size.width * 0.42, b.origin.y + MIN(120, b.size.height * 0.25) + slot * 52);
    BOOL tapped = NO;
    // Working agents walk round the editor touching its controls; writers go to their line.
    if (![c[@"verb"] isEqual:@"writing"] && ![c[@"verb"] isEqual:@"agree on"]) {
      NSDictionary *before = self.tour[agent];
      NSValue *t = [self touchFor:c agent:agent window:win order:slot];
      if (t) {
        tipCG = t.pointValue;
        tapped = before != self.tour[agent];
      }
    }
    [self maybeJump:c window:win];
    // After a jump the agent's pointer rides the caret on its line, until you touch anything.
    if ([agent isEqual:self.caretAgent] && self.lastJump && ACIdle() >= -self.lastJump.timeIntervalSinceNow - 0.5) {
      NSRect caret;
      if (self.caretPid == [win[@"pid"] intValue] && ACCaret(self.caretPid, &caret) && NSPointInRect(caret.origin, b))
        tipCG = NSMakePoint(caret.origin.x + 2, NSMidY(caret));
    } else if ([agent isEqual:self.caretAgent]) {
      self.caretAgent = nil;
    }
    if (tipCG.y > NSMaxY(b) - 40) continue;

    // Covered? The first normal window under the tip, front to back, must be this one.
    NSDictionary *top = nil;
    for (NSDictionary *e in all) if (NSPointInRect(tipCG, [e[@"b"] rectValue])) { top = e; break; }
    if (top != win) continue;

    NSPanel *p = [self panelFor:agent];
    ACCursorView *v = (ACCursorView *)p.contentView;
    NSSize sz = [ACCursorView sizeFor:c];
    NSPoint tip = NSMakePoint(tipCG.x, primaryH - tipCG.y);  // to Cocoa, bottom-left origin
    NSRect f = NSMakeRect(round(tip.x - kACTipX), round(tip.y - (sz.height - kACTipY)), sz.width, sz.height);
    if (![v.info isEqual:c]) {
      v.info = c;
      v.needsDisplay = YES;
    }
    if (p.isVisible && !NSEqualRects(p.frame, f)) {
      [NSAnimationContext
          runAnimationGroup:^(NSAnimationContext *ctx) {
            ctx.duration = 0.45;
            ctx.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
            [p.animator setFrame:f display:YES];
          }
          completionHandler:^{
            if (tapped) ACTap(p);
          }];
    } else if (!p.isVisible) {
      [p setFrame:f display:YES];
      [p orderFrontRegardless];
    }
    [shown addObject:agent];
  }
  for (NSString *a in self.panels) if (![shown containsObject:a]) [self.panels[a] orderOut:nil];
}
@end
