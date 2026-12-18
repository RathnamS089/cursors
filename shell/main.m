// Fix This: the thin Objective-C AppKit shell. A menu bar icon and a floating panel with an
// animated radial gradient; microphone and speech (on-device) and spoken replies. All the work
// (screen via Freefall, agents, branches, reviews, merges) is in the Rust core, see fixcore.h.

#import <AVFoundation/AVFoundation.h>
#import <Carbon/Carbon.h>
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import <Speech/Speech.h>
#import "fixcore.h"

static NSString *const kAgents[] = {@"claude", @"codex", @"gemini"};
static NSString *AgentLabel(NSString *a) {
  if ([a isEqual:@"claude"]) return @"Claude";
  if ([a isEqual:@"codex"]) return @"Codex";
  return @"Gemini";
}

// Call the core and parse its JSON answer.
static id Core(char *s) {
  if (!s) return nil;
  NSData *d = [NSData dataWithBytes:s length:strlen(s)];
  fx_free(s);
  return [NSJSONSerialization JSONObjectWithData:d options:0 error:nil];
}

static NSColor *Hex(uint32_t rgb, CGFloat a) {
  return [NSColor colorWithSRGBRed:((rgb >> 16) & 255) / 255.0 green:((rgb >> 8) & 255) / 255.0 blue:(rgb & 255) / 255.0 alpha:a];
}

#pragma mark - Gradient background

// Radial gradient centred at 50% 20% (from the top), stops 35..100%, breathing slowly.
@interface GradientView : NSView
@end
@implementation GradientView
- (instancetype)initWithFrame:(NSRect)r {
  if ((self = [super initWithFrame:r])) {
    self.wantsLayer = YES;
    CAGradientLayer *g = [CAGradientLayer layer];
    g.type = kCAGradientLayerRadial;
    uint32_t cols[] = {0x0A0A0A, 0x2979FF, 0xFF80AB, 0xFF6D00, 0xFFD600, 0x00E676, 0x3D5AFE};
    NSMutableArray *cs = [NSMutableArray array];
    for (int i = 0; i < 7; i++) [cs addObject:(__bridge id)Hex(cols[i], 1).CGColor];
    g.colors = cs;
    g.locations = @[ @0.35, @0.50, @0.60, @0.70, @0.80, @0.90, @1.0 ];
    // Layer space has y going up, so 20% from the top is y = 0.8. The end point sets the
    // ellipse's radii: out to the farthest corner, like CSS's default radial-gradient.
    g.startPoint = CGPointMake(0.5, 0.8);
    CGPoint end = CGPointMake(0.5 + 0.5 * 1.414, 0.8 - 0.8 * 1.414);
    g.endPoint = end;
    self.layer = g;

    CABasicAnimation *breathe = [CABasicAnimation animationWithKeyPath:@"endPoint"];
    breathe.fromValue = [NSValue valueWithPoint:NSPointFromCGPoint(end)];
    breathe.toValue = [NSValue valueWithPoint:NSMakePoint(0.5 + 0.5 * 1.414 * 1.14, 0.8 - 0.8 * 1.414 * 1.14)];
    breathe.duration = 7.0;
    breathe.autoreverses = YES;
    breathe.repeatCount = HUGE_VALF;
    breathe.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
    if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) [g addAnimation:breathe forKey:@"breathe"];
  }
  return self;
}
@end

#pragma mark - Trace timeline

// A waterfall of the newest fix run's spans (from fx_trace): header, time ruler, one row per
// span with its kind icon, name (children indented), a bar placed by start/end, detail and
// duration; a playhead at "now" while it runs. Click a row for its detail.
static const CGFloat kTPad = 10, kTHeader = 28, kTRuler = 20, kTRow = 20;

static NSString *Dur(double ms) {
  if (ms < 1000) return [NSString stringWithFormat:@"%.0fms", ms];
  if (ms < 60000) return [NSString stringWithFormat:@"%.1fs", ms / 1000];
  int s = (int)(ms / 1000);
  return [NSString stringWithFormat:@"%dm%02ds", s / 60, s % 60];
}

static NSString *Tick(double ms) {
  if (ms == 0) return @"0";
  if (ms < 1000) return [NSString stringWithFormat:@"%.0fms", ms];
  if (ms < 60000) return [NSString stringWithFormat:@"%gs", ms / 1000];
  int s = (int)(ms / 1000);
  return s % 60 ? [NSString stringWithFormat:@"%dm%ds", s / 60, s % 60] : [NSString stringWithFormat:@"%dm", s / 60];
}

static NSColor *AgentColor(NSString *agent) {
  if ([agent isEqual:@"codex"]) return Hex(0x2979FF, 1);
  if ([agent isEqual:@"claude"]) return Hex(0xFF6D00, 1);
  if ([agent isEqual:@"gemini"]) return Hex(0x00E676, 1);
  return Hex(0xFFD600, 1);
}

static void DrawText(NSString *t, NSRect r, NSFont *f, NSColor *c, NSTextAlignment align) {
  NSMutableParagraphStyle *p = [[NSMutableParagraphStyle alloc] init];
  p.lineBreakMode = NSLineBreakByTruncatingTail;
  p.alignment = align;
  [t ?: @"" drawWithRect:r options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingTruncatesLastVisibleLine
          attributes:@{NSFontAttributeName : f, NSForegroundColorAttributeName : c, NSParagraphStyleAttributeName : p}];
}

static CGFloat TextWidth(NSString *t, NSFont *f) { return [t sizeWithAttributes:@{NSFontAttributeName : f}].width; }

@interface TraceView : NSView
@property(nonatomic) NSDictionary *trace;
@property NSArray<NSDictionary *> *rows;  // spans in display order, with "depth" and "agent"
@property NSString *selected;
@property(copy) void (^onSelect)(NSDictionary *span);
- (CGFloat)contentHeight;
@end

@implementation TraceView
- (BOOL)isFlipped { return YES; }

- (void)setTrace:(NSDictionary *)t {
  _trace = t;
  NSArray *spans = t[@"spans"];
  NSMutableDictionary<NSString *, NSMutableArray *> *kids = [NSMutableDictionary dictionary];
  NSMutableArray *roots = [NSMutableArray array];
  for (NSDictionary *sp in spans) {
    id p = sp[@"parent_id"];
    if ([p isKindOfClass:NSString.class]) {
      if (!kids[p]) kids[p] = [NSMutableArray array];
      [kids[p] addObject:sp];
    } else {
      [roots addObject:sp];
    }
  }
  NSArray *order = @[ @"agent.codex", @"agent.claude", @"agent.gemini" ];
  [roots sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
    NSUInteger ia = [order indexOfObject:a[@"label"]], ib = [order indexOfObject:b[@"label"]];
    if (ia != ib) return ia < ib ? NSOrderedAscending : NSOrderedDescending;
    return [a[@"start_ms"] compare:b[@"start_ms"]];
  }];
  NSMutableArray *rows = [NSMutableArray array];
  __block void (^walk)(NSDictionary *, int, NSString *);
  __block __weak void (^weakWalk)(NSDictionary *, int, NSString *);
  walk = ^(NSDictionary *sp, int depth, NSString *agent) {
    NSMutableDictionary *row = [sp mutableCopy];
    row[@"depth"] = @(depth);
    row[@"agent"] = agent;
    [rows addObject:row];
    NSArray *ch = [kids[sp[@"id"]] sortedArrayUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
      return [a[@"start_ms"] compare:b[@"start_ms"]];
    }];
    for (NSDictionary *c in ch) weakWalk(c, depth + 1, agent);
  };
  weakWalk = walk;
  for (NSDictionary *r in roots) {
    NSString *label = r[@"label"];
    walk(r, 0, [label hasPrefix:@"agent."] ? [label substringFromIndex:6] : @"");
  }
  self.rows = rows;
  self.needsDisplay = YES;
}

- (CGFloat)contentHeight { return kTHeader + kTRuler + self.rows.count * kTRow + 6; }

- (double)total {
  double t = [self.trace[@"running"] boolValue] ? [self.trace[@"now_ms"] doubleValue] : 0;
  for (NSDictionary *r in self.rows) {
    id e = r[@"end_ms"];
    t = MAX(t, [e isKindOfClass:NSNumber.class] ? [e doubleValue] : [r[@"start_ms"] doubleValue]);
  }
  return MAX(t, 1000) * 1.04;
}

- (void)drawRect:(NSRect)dirty {
  NSRect b = self.bounds;
  BOOL running = [self.trace[@"running"] boolValue];
  BOOL still = NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
  NSFont *mono = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightRegular];
  NSFont *monoB = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightSemibold];
  NSFont *small = [NSFont monospacedSystemFontOfSize:10 weight:NSFontWeightRegular];
  NSColor *white = NSColor.whiteColor, *dim = [NSColor colorWithWhite:1 alpha:0.6];

  // Header: run id, agents and span count, Running/Done pill.
  NSString *pill = running ? @"Running" : @"Done";
  NSColor *pillC = running ? Hex(0xFFD600, 1) : Hex(0x00E676, 1);
  CGFloat pw = TextWidth(pill, small) + 16;
  NSRect pr = NSMakeRect(NSMaxX(b) - kTPad - pw, 6, pw, 16);
  [[pillC colorWithAlphaComponent:0.16] setFill];
  [[NSBezierPath bezierPathWithRoundedRect:pr xRadius:8 yRadius:8] fill];
  DrawText(pill, NSInsetRect(pr, 0, 1.5), small, pillC, NSTextAlignmentCenter);
  NSString *runId = [NSString stringWithFormat:@"run %@", self.trace[@"run_id"]];
  CGFloat rw = TextWidth(runId, monoB);
  DrawText(runId, NSMakeRect(kTPad, 7, rw + 2, 16), monoB, white, NSTextAlignmentLeft);
  NSString *sub = [NSString stringWithFormat:@"codex · claude · gemini · %lu spans", (unsigned long)self.rows.count];
  DrawText(sub, NSMakeRect(kTPad + rw + 10, 7, NSMinX(pr) - kTPad - rw - 16, 16), mono, dim, NSTextAlignmentLeft);

  // Columns.
  CGFloat w = b.size.width;
  CGFloat nameW = MIN(180, floor(w * 0.34));
  CGFloat rightW = MIN(150, floor(w * 0.28));
  CGFloat x0 = kTPad + nameW + 8, x1 = w - kTPad - rightW - 8;
  double total = [self total];
  CGFloat (^X)(double) = ^CGFloat(double ms) { return x0 + (x1 - x0) * ms / total; };
  CGFloat top = kTHeader, rowsTop = kTHeader + kTRuler, bottom = rowsTop + self.rows.count * kTRow;

  // Ruler with nice ticks and gridlines.
  double steps[] = {100, 200, 500, 1000, 2000, 5000, 10000, 15000, 30000, 60000, 120000, 300000, 600000, 1200000};
  int maxTicks = MAX(2, (int)((x1 - x0) / 52));
  double step = steps[13];
  for (int i = 0; i < 14; i++) if (total / steps[i] <= maxTicks) { step = steps[i]; break; }
  [[NSColor colorWithWhite:1 alpha:0.12] setFill];
  NSRectFill(NSMakeRect(x0, rowsTop - 1, x1 - x0, 0.5));
  for (double t = 0; t <= total; t += step) {
    CGFloat x = round(X(t)) + 0.25;
    [[NSColor colorWithWhite:1 alpha:0.07] setFill];
    NSRectFill(NSMakeRect(x, rowsTop, 0.5, bottom - rowsTop));
    DrawText(Tick(t), NSMakeRect(x - 30, top + 3, 60, 14), small, dim, NSTextAlignmentCenter);
  }

  // Rows.
  double pulse = still ? 1 : 0.7 + 0.3 * sin(CACurrentMediaTime() * 4);
  double now = [self.trace[@"now_ms"] doubleValue];
  for (NSUInteger i = 0; i < self.rows.count; i++) {
    NSDictionary *r = self.rows[i];
    CGFloat y = rowsTop + i * kTRow;
    NSString *kind = r[@"kind"], *status = r[@"status"], *label = r[@"label"];
    BOOL open = ![r[@"end_ms"] isKindOfClass:NSNumber.class];
    BOOL err = [status isEqual:@"error"], cached = [status isEqual:@"cached"];
    if ([self.selected isEqual:r[@"id"]]) {
      [[NSColor colorWithWhite:1 alpha:0.09] setFill];
      [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(4, y + 1, w - 8, kTRow - 2) xRadius:5 yRadius:5] fill];
    }
    CGFloat alpha = cached ? 0.4 : 1;
    NSColor *base = err ? Hex(0xFF5252, 1) : AgentColor(r[@"agent"]);

    // Icon and name, indented under the parent.
    CGFloat ix = kTPad + [r[@"depth"] intValue] * 12;
    NSString *sym = [kind isEqual:@"model"] ? @"cpu"
                  : [kind isEqual:@"tool"] ? @"wrench.and.screwdriver"
                  : [kind isEqual:@"io"]   ? @"doc.text"
                  : [label hasPrefix:@"review"] ? @"person.2" : @"person.crop.circle";
    NSImage *img = [NSImage imageWithSystemSymbolName:sym accessibilityDescription:kind];
    NSImageSymbolConfiguration *cfg = [[NSImageSymbolConfiguration configurationWithPointSize:10 weight:NSFontWeightMedium]
        configurationByApplyingConfiguration:[NSImageSymbolConfiguration configurationWithPaletteColors:@[ [(err ? base : dim) colorWithAlphaComponent:alpha] ]]];
    img = [img imageWithSymbolConfiguration:cfg];
    if (img) {
      NSSize s = img.size;
      [img drawInRect:NSMakeRect(ix + (12 - s.width) / 2, y + (kTRow - s.height) / 2, s.width, s.height) fromRect:NSZeroRect
            operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
    }
    int attempt = [r[@"attempt"] intValue];
    NSString *badge = attempt > 1 ? [NSString stringWithFormat:@"×%d", attempt] : nil;
    CGFloat nx = ix + 16, nmax = kTPad + nameW - nx - (badge ? 22 : 0);
    NSColor *nameC = err ? base : [NSColor colorWithWhite:1 alpha:(cached ? 0.45 : ([r[@"depth"] intValue] ? 0.85 : 1))];
    CGFloat nw = MIN(TextWidth(label, mono) + 2, MAX(nmax, 10));
    DrawText(label, NSMakeRect(nx, y + 3, nw, 14), [r[@"depth"] intValue] ? mono : monoB, nameC, NSTextAlignmentLeft);
    if (badge) {
      NSRect br = NSMakeRect(nx + nw + 3, y + 4, 19, 12);
      [[NSColor colorWithWhite:1 alpha:0.14] setFill];
      [[NSBezierPath bezierPathWithRoundedRect:br xRadius:6 yRadius:6] fill];
      DrawText(badge, NSOffsetRect(br, 0, -0.5), [NSFont monospacedSystemFontOfSize:9 weight:NSFontWeightSemibold], white, NSTextAlignmentCenter);
    }

    // Bar.
    double st = [r[@"start_ms"] doubleValue], en = open ? now : [r[@"end_ms"] doubleValue];
    CGFloat bx = X(st), bw = MAX(3, X(en) - bx);
    CGFloat kindA = [kind isEqual:@"agent"] ? 0.9 : [kind isEqual:@"model"] ? 0.75 : [kind isEqual:@"tool"] ? 0.6 : 0.5;
    if (err) kindA = 0.9;
    [[base colorWithAlphaComponent:kindA * alpha * (open ? pulse : 1)] setFill];
    CGFloat bh = [kind isEqual:@"agent"] ? 10 : 8;
    [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(bx, y + (kTRow - bh) / 2, bw, bh) xRadius:bh / 2 yRadius:bh / 2] fill];

    // Detail and duration, right-aligned.
    NSString *dur = open ? @"…" : Dur(en - st);
    CGFloat dw = 46;
    DrawText(dur, NSMakeRect(w - kTPad - dw, y + 3, dw, 14), mono, [NSColor colorWithWhite:1 alpha:0.6 * alpha], NSTextAlignmentRight);
    NSString *detail = [r[@"detail"] isKindOfClass:NSString.class] ? r[@"detail"] : @"";
    DrawText(detail, NSMakeRect(x1 + 8, y + 3, rightW - dw - 4, 14), small,
             err ? [base colorWithAlphaComponent:0.9] : [NSColor colorWithWhite:1 alpha:0.6 * alpha], NSTextAlignmentRight);
  }

  // Playhead at "now".
  if (running) {
    CGFloat x = round(X(now)) + 0.5;
    [[NSColor colorWithWhite:1 alpha:0.85] setFill];
    NSRectFill(NSMakeRect(x - 0.5, rowsTop - 4, 1, bottom - rowsTop + 4));
    NSBezierPath *tri = [NSBezierPath bezierPath];
    [tri moveToPoint:NSMakePoint(x - 4, rowsTop - 8)];
    [tri lineToPoint:NSMakePoint(x + 4, rowsTop - 8)];
    [tri lineToPoint:NSMakePoint(x, rowsTop - 3)];
    [tri closePath];
    [tri fill];
  }
}

- (void)mouseDown:(NSEvent *)e {
  NSPoint p = [self convertPoint:e.locationInWindow fromView:nil];
  NSInteger i = (NSInteger)floor((p.y - kTHeader - kTRuler) / kTRow);
  NSDictionary *span = (i >= 0 && i < (NSInteger)self.rows.count) ? self.rows[i] : nil;
  self.selected = span && ![self.selected isEqual:span[@"id"]] ? span[@"id"] : nil;
  self.needsDisplay = YES;
  if (self.onSelect) self.onSelect(self.selected ? span : nil);
}

- (NSDictionary *)selectedSpan {
  for (NSDictionary *r in self.rows) if ([r[@"id"] isEqual:self.selected]) return r;
  return nil;
}
@end

@interface FlippedView : NSView
@end
@implementation FlippedView
- (BOOL)isFlipped { return YES; }
@end

@interface FXPanel : NSPanel
@end
@implementation FXPanel
- (BOOL)canBecomeKeyWindow { return YES; }
@end

#pragma mark - App

@interface App : NSObject <NSApplicationDelegate, NSTextFieldDelegate>
@property NSStatusItem *item;
@property FXPanel *panel;
@property NSTextField *repoLabel, *status, *input;
@property NSButton *repoButton, *micButton, *sendButton, *screenBox, *speakBox;
@property NSSegmentedControl *mode;
@property NSPopUpButton *geminiModel;
@property NSMutableDictionary<NSString *, NSButton *> *agentBoxes, *signInButtons;
@property NSStackView *results;
@property NSScrollView *scroll;
@property TraceView *traceView;
@property NSScrollView *traceScroll;
@property NSStackView *traceCard;
@property NSTextField *traceDetail;
@property NSLayoutConstraint *traceHeight;
@property BOOL traceShown;
@property long long version;
@property NSMutableSet<NSString *> *spoken;
@property NSDictionary *snap;
// Voice
@property AVAudioEngine *audio;
@property SFSpeechRecognizer *recognizer;
@property SFSpeechAudioBufferRecognitionRequest *request;
@property SFSpeechRecognitionTask *task;
@property BOOL listening;
@property AVSpeechSynthesizer *voice;
- (void)hotKey;
@end

static App *gApp;

static OSStatus HotKeyHandler(EventHandlerCallRef next, EventRef ev, void *data) {
  dispatch_async(dispatch_get_main_queue(), ^{ [gApp hotKey]; });
  return noErr;
}

@implementation App

- (void)applicationDidFinishLaunching:(NSNotification *)n {
  gApp = self;
  self.spoken = [NSMutableSet set];
  self.agentBoxes = [NSMutableDictionary dictionary];
  self.signInButtons = [NSMutableDictionary dictionary];
  self.voice = [[AVSpeechSynthesizer alloc] init];
  self.version = -1;

  self.item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
  self.item.button.image = [NSImage imageWithSystemSymbolName:@"wand.and.stars" accessibilityDescription:@"Fix This"];
  self.item.button.target = self;
  self.item.button.action = @selector(togglePanel);

  [self buildPanel];
  self.snap = Core(fx_init());
  [self render];
  [NSTimer scheduledTimerWithTimeInterval:0.5 target:self selector:@selector(poll) userInfo:nil repeats:YES];
  [NSTimer scheduledTimerWithTimeInterval:30 target:self selector:@selector(recheckSignIn) userInfo:nil repeats:YES];
  [NSTimer scheduledTimerWithTimeInterval:0.2 target:self selector:@selector(pollTrace) userInfo:nil repeats:YES];

  // ⌥Space: show the panel and listen; press again to send.
  EventTypeSpec spec = {kEventClassKeyboard, kEventHotKeyPressed};
  InstallApplicationEventHandler(&HotKeyHandler, 1, &spec, NULL, NULL);
  EventHotKeyRef ref;
  EventHotKeyID hid = {'FXTS', 1};
  RegisterEventHotKey(kVK_Space, optionKey, hid, GetApplicationEventTarget(), 0, &ref);

  [self showPanel];

  // FIX_THIS_TEST_SUBMIT="…": for a scripted test, send that fix request (no screenshot) to
  // every signed-in agent once the sign-in checks are done.
  NSString *test = NSProcessInfo.processInfo.environment[@"FIX_THIS_TEST_SUBMIT"];
  if (test.length) [self testSubmit:test tries:0];
}

- (void)testSubmit:(NSString *)text tries:(int)n {
  NSDictionary *si = self.snap[@"sign_in"];
  if ((si.count < 3 && n < 60)) {
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{ [self testSubmit:text tries:n + 1]; });
    return;
  }
  self.input.stringValue = text;
  self.screenBox.state = NSControlStateValueOff;
  self.mode.selectedSegment = 0;
  [self send];
}

- (void)recheckSignIn {
  for (NSString *a in self.snap[@"sign_in"]) {
    if (![self.snap[@"sign_in"][a] isEqual:@"ready"]) { fx_refresh_sign_in(); return; }
  }
}

#pragma mark Panel

static NSTextField *Label(NSString *s, CGFloat size, NSFontWeight w, CGFloat alpha) {
  NSTextField *t = [NSTextField wrappingLabelWithString:s ?: @""];
  t.font = [NSFont systemFontOfSize:size weight:w];
  t.textColor = [NSColor colorWithWhite:1 alpha:alpha];
  t.selectable = YES;
  return t;
}

static NSView *Card(NSArray<NSView *> *views, CGFloat spacing) {
  NSStackView *s = [NSStackView stackViewWithViews:views];
  s.orientation = NSUserInterfaceLayoutOrientationVertical;
  s.alignment = NSLayoutAttributeLeading;
  s.spacing = spacing;
  s.edgeInsets = NSEdgeInsetsMake(12, 14, 12, 14);
  s.wantsLayer = YES;
  s.layer.backgroundColor = [NSColor colorWithWhite:0 alpha:0.55].CGColor;
  s.layer.cornerRadius = 14;
  s.layer.borderWidth = 1;
  s.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.12].CGColor;
  return s;
}

static NSStackView *Row(NSArray<NSView *> *views) {
  NSStackView *s = [NSStackView stackViewWithViews:views];
  s.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  s.spacing = 8;
  s.alignment = NSLayoutAttributeCenterY;
  return s;
}

- (NSButton *)button:(NSString *)title action:(SEL)sel {
  NSButton *b = [NSButton buttonWithTitle:title target:self action:sel];
  b.bezelStyle = NSBezelStyleRounded;
  b.controlSize = NSControlSizeSmall;
  b.font = [NSFont systemFontOfSize:12];
  return b;
}

- (void)buildPanel {
  NSRect frame = NSMakeRect(0, 0, 470, 660);
  self.panel = [[FXPanel alloc] initWithContentRect:frame
                                          styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel | NSWindowStyleMaskResizable
                                            backing:NSBackingStoreBuffered
                                              defer:NO];
  self.panel.level = NSFloatingWindowLevel;
  self.panel.opaque = NO;
  self.panel.backgroundColor = NSColor.clearColor;
  self.panel.hasShadow = YES;
  self.panel.movableByWindowBackground = YES;
  self.panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
  self.panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
  self.panel.minSize = NSMakeSize(420, 480);

  GradientView *bg = [[GradientView alloc] initWithFrame:frame];
  bg.layer.cornerRadius = 20;
  bg.layer.masksToBounds = YES;
  self.panel.contentView = bg;

  // Header
  NSTextField *title = Label(@"Fix This", 20, NSFontWeightBold, 1);
  title.selectable = NO;
  NSTextField *hint = Label(@"⌥Space to talk", 11, NSFontWeightRegular, 0.6);
  hint.selectable = NO;
  NSButton *close = [self button:@"Hide" action:@selector(hidePanel)];
  NSView *spacer = [[NSView alloc] init];
  [spacer setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  NSStackView *header = Row(@[ title, hint, spacer, close ]);

  // Repo
  self.repoLabel = Label(@"No repo picked", 12, NSFontWeightMedium, 0.9);
  self.repoLabel.lineBreakMode = NSLineBreakByTruncatingMiddle;
  self.repoLabel.maximumNumberOfLines = 1;
  self.repoButton = [self button:@"Choose repo…" action:@selector(chooseRepo)];
  NSView *sp2 = [[NSView alloc] init];
  [sp2 setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  NSStackView *repoRow = Row(@[ self.repoLabel, sp2, self.repoButton ]);

  // Agents
  NSMutableArray *agentViews = [NSMutableArray array];
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    NSButton *box = [NSButton checkboxWithTitle:AgentLabel(a) target:nil action:nil];
    box.state = NSControlStateValueOn;
    box.font = [NSFont systemFontOfSize:13 weight:NSFontWeightSemibold];
    self.agentBoxes[a] = box;
    NSButton *sign = [self button:@"Sign in" action:@selector(signIn:)];
    sign.identifier = a;
    sign.hidden = YES;
    self.signInButtons[a] = sign;
    [agentViews addObject:Row(@[ box, sign ])];
  }
  NSStackView *agentRow = Row(agentViews);
  agentRow.spacing = 14;

  self.geminiModel = [[NSPopUpButton alloc] initWithFrame:NSZeroRect pullsDown:NO];
  self.geminiModel.controlSize = NSControlSizeSmall;
  self.geminiModel.font = [NSFont systemFontOfSize:11];
  self.geminiModel.target = self;
  self.geminiModel.action = @selector(pickGeminiModel);
  NSStackView *modelRow = Row(@[ Label(@"Gemini model", 11, NSFontWeightRegular, 0.7), self.geminiModel ]);

  self.mode = [NSSegmentedControl segmentedControlWithLabels:@[ @"Fix it", @"Talk" ]
                                                trackingMode:NSSegmentSwitchTrackingSelectOne
                                                      target:self
                                                      action:@selector(modeChanged)];
  self.mode.selectedSegment = 0;
  self.screenBox = [NSButton checkboxWithTitle:@"Show my screen" target:nil action:nil];
  self.screenBox.state = NSControlStateValueOn;
  self.speakBox = [NSButton checkboxWithTitle:@"Speak replies" target:nil action:nil];
  self.speakBox.state = NSControlStateValueOn;
  NSStackView *optRow = Row(@[ self.mode, self.screenBox, self.speakBox ]);
  optRow.spacing = 12;

  self.input = [[NSTextField alloc] init];
  self.input.placeholderString = @"Say or type: fix this, the button overlaps…";
  self.input.font = [NSFont systemFontOfSize:13];
  self.input.delegate = self;
  self.input.bezelStyle = NSTextFieldRoundedBezel;
  self.input.target = self;
  self.input.action = @selector(send);
  self.micButton = [self button:@"Mic" action:@selector(toggleListening)];
  self.sendButton = [self button:@"Send" action:@selector(send)];
  self.sendButton.keyEquivalent = @"\r";
  NSStackView *inputRow = Row(@[ self.input, self.micButton, self.sendButton ]);
  [self.input setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];

  self.status = Label(@"", 11, NSFontWeightRegular, 0.8);

  NSView *controls = Card(@[ repoRow, agentRow, modelRow, optRow, inputRow, self.status ], 10);
  for (NSView *v in @[ repoRow, inputRow ]) {
    [v.widthAnchor constraintEqualToAnchor:controls.widthAnchor constant:-28].active = YES;
  }

  // Results
  self.results = [[NSStackView alloc] init];
  self.results.orientation = NSUserInterfaceLayoutOrientationVertical;
  self.results.alignment = NSLayoutAttributeLeading;
  self.results.spacing = 10;
  self.results.translatesAutoresizingMaskIntoConstraints = NO;
  FlippedView *doc = [[FlippedView alloc] init];
  doc.translatesAutoresizingMaskIntoConstraints = NO;
  [doc addSubview:self.results];
  self.scroll = [[NSScrollView alloc] init];
  self.scroll.drawsBackground = NO;
  self.scroll.hasVerticalScroller = YES;
  self.scroll.documentView = doc;
  self.scroll.translatesAutoresizingMaskIntoConstraints = NO;
  NSClipView *clip = self.scroll.contentView;
  [NSLayoutConstraint activateConstraints:@[
    [doc.leadingAnchor constraintEqualToAnchor:clip.leadingAnchor],
    [doc.topAnchor constraintEqualToAnchor:clip.topAnchor],
    [doc.widthAnchor constraintEqualToAnchor:clip.widthAnchor],
    [self.results.leadingAnchor constraintEqualToAnchor:doc.leadingAnchor],
    [self.results.trailingAnchor constraintEqualToAnchor:doc.trailingAnchor],
    [self.results.topAnchor constraintEqualToAnchor:doc.topAnchor],
    [self.results.bottomAnchor constraintEqualToAnchor:doc.bottomAnchor],
  ]];

  // Trace timeline: hidden until Codex, Claude and Gemini are all running on one fix.
  self.traceView = [[TraceView alloc] initWithFrame:NSMakeRect(0, 0, 400, 100)];
  self.traceScroll = [[NSScrollView alloc] init];
  self.traceScroll.drawsBackground = NO;
  self.traceScroll.hasVerticalScroller = YES;
  self.traceScroll.autohidesScrollers = YES;
  self.traceScroll.documentView = self.traceView;
  self.traceScroll.translatesAutoresizingMaskIntoConstraints = NO;
  self.traceHeight = [self.traceScroll.heightAnchor constraintEqualToConstant:120];
  self.traceHeight.active = YES;
  self.traceDetail = Label(@"Click a span for its detail.", 10, NSFontWeightRegular, 0.6);
  self.traceDetail.font = [NSFont monospacedSystemFontOfSize:10 weight:NSFontWeightRegular];
  __weak App *weakSelf = self;
  self.traceView.onSelect = ^(NSDictionary *sp) { [weakSelf showSpan:sp]; };
  self.traceCard = [NSStackView stackViewWithViews:@[ self.traceScroll, self.traceDetail ]];
  self.traceCard.orientation = NSUserInterfaceLayoutOrientationVertical;
  self.traceCard.alignment = NSLayoutAttributeLeading;
  self.traceCard.spacing = 4;
  self.traceCard.edgeInsets = NSEdgeInsetsMake(4, 4, 8, 14);
  self.traceCard.wantsLayer = YES;
  self.traceCard.layer.backgroundColor = [NSColor colorWithWhite:1 alpha:0.08].CGColor;
  self.traceCard.layer.cornerRadius = 14;
  self.traceCard.layer.borderWidth = 0.5;
  self.traceCard.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.18].CGColor;
  [self.traceScroll.widthAnchor constraintEqualToAnchor:self.traceCard.widthAnchor constant:-8].active = YES;
  [self.traceDetail.widthAnchor constraintEqualToAnchor:self.traceCard.widthAnchor constant:-24].active = YES;
  self.traceCard.hidden = YES;

  NSStackView *main = [NSStackView stackViewWithViews:@[ header, controls, self.traceCard, self.scroll ]];
  main.orientation = NSUserInterfaceLayoutOrientationVertical;
  main.alignment = NSLayoutAttributeLeading;
  main.spacing = 12;
  main.edgeInsets = NSEdgeInsetsMake(16, 16, 16, 16);
  main.translatesAutoresizingMaskIntoConstraints = NO;
  [bg addSubview:main];
  [NSLayoutConstraint activateConstraints:@[
    [main.leadingAnchor constraintEqualToAnchor:bg.leadingAnchor],
    [main.trailingAnchor constraintEqualToAnchor:bg.trailingAnchor],
    [main.topAnchor constraintEqualToAnchor:bg.topAnchor],
    [main.bottomAnchor constraintEqualToAnchor:bg.bottomAnchor],
    [header.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-32],
    [controls.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-32],
    [self.traceCard.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-32],
    [self.scroll.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-32],
  ]];
  [self.scroll setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationVertical];
}

- (void)togglePanel {
  if (self.panel.isVisible) [self hidePanel];
  else [self showPanel];
}

- (void)showPanel {
  if (!self.panel.isVisible) {
    NSRect s = NSScreen.mainScreen.visibleFrame;
    NSRect f = self.panel.frame;
    [self.panel setFrameOrigin:NSMakePoint(NSMaxX(s) - f.size.width - 16, NSMaxY(s) - f.size.height - 8)];
  }
  [self.panel makeKeyAndOrderFront:nil];
  [NSApp activateIgnoringOtherApps:YES];
  [self.panel makeFirstResponder:self.input];
}

- (void)hidePanel { [self.panel orderOut:nil]; }

#pragma mark Actions

- (void)chooseRepo {
  NSOpenPanel *op = [NSOpenPanel openPanel];
  op.canChooseDirectories = YES;
  op.canChooseFiles = NO;
  op.prompt = @"Use this repo";
  op.message = @"Pick the git folder the agents should fix. Each fix goes on its own branch.";
  [NSApp activateIgnoringOtherApps:YES];
  self.panel.level = NSNormalWindowLevel;
  if ([op runModal] == NSModalResponseOK) {
    NSDictionary *r = Core(fx_set_repo(op.URL.path.fileSystemRepresentation));
    [self setStatusText:[r[@"ok"] boolValue] ? [NSString stringWithFormat:@"Agents will work on %@ (%@).", [r[@"repo"] lastPathComponent], r[@"branch"]] : r[@"error"]];
  }
  self.panel.level = NSFloatingWindowLevel;
  [self poll];
}

- (void)pickGeminiModel { fx_set_gemini_model(self.geminiModel.titleOfSelectedItem.UTF8String); }

- (void)modeChanged {
  self.input.placeholderString = self.mode.selectedSegment == 0 ? @"Say or type: fix this, the button overlaps…"
                                                                 : @"Ask the agents anything about your project…";
}

- (void)signIn:(NSButton *)b {
  char *c = fx_login_command(b.identifier.UTF8String);
  NSString *cmd = [NSString stringWithUTF8String:c];
  fx_free(c);
  NSString *src = [NSString stringWithFormat:@"tell application \"Terminal\"\nactivate\ndo script \"%@\"\nend tell", cmd];
  NSDictionary *err = nil;
  [[[NSAppleScript alloc] initWithSource:src] executeAndReturnError:&err];
  [self setStatusText:err ? [NSString stringWithFormat:@"Run this in Terminal: %@", cmd]
                          : [NSString stringWithFormat:@"Finish %@'s sign-in in Terminal and your browser.", AgentLabel(b.identifier)]];
}

- (void)setStatusText:(NSString *)s { self.status.stringValue = s ?: @""; }

- (void)send {
  if (self.listening) { [self stopListening:YES]; return; }
  NSString *text = [self.input.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if (!text.length) return;

  NSString *mode = self.mode.selectedSegment == 0 ? @"fix" : @"talk";
  NSMutableArray *agents = [NSMutableArray array];
  for (int i = 0; i < 3; i++)
    if (self.agentBoxes[kAgents[i]].state == NSControlStateValueOn && self.agentBoxes[kAgents[i]].enabled) [agents addObject:kAgents[i]];

  // "Claude, why is…" or "ask Gemini …" talks to that agent alone.
  NSString *lower = text.lowercaseString;
  for (int i = 0; i < 3; i++) {
    NSString *name = AgentLabel(kAgents[i]).lowercaseString;
    for (NSString *p in @[ @"", @"hey ", @"ask " ]) {
      NSString *lead = [p stringByAppendingString:name];
      if ([lower hasPrefix:lead] && lower.length > lead.length && ![lower hasPrefix:[lead stringByAppendingString:@" fix"]]) {
        unichar c = [lower characterAtIndex:lead.length];
        if (c == ',' || c == ' ' || c == ':') { mode = @"talk"; agents = [@[ kAgents[i] ] mutableCopy]; }
      }
    }
  }
  if ([lower hasPrefix:@"fix "] || [lower isEqual:@"fix this"] || [lower containsString:@"fix this"]) mode = @"fix";

  BOOL screen = self.screenBox.state == NSControlStateValueOn;
  NSDictionary *req = @{@"mode" : mode, @"text" : text, @"agents" : agents, @"screen" : @(screen)};
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  self.sendButton.enabled = NO;
  [self setStatusText:screen ? @"Looking at your screen through Freefall…" : @"Sending…"];
  if (screen) [self.panel orderOut:nil];

  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.35 * NSEC_PER_SEC)), dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    NSDictionary *r = Core(fx_submit(json.UTF8String));
    dispatch_async(dispatch_get_main_queue(), ^{
      self.sendButton.enabled = YES;
      if (screen) [self showPanel];
      if ([r[@"ok"] boolValue]) {
        self.input.stringValue = @"";
        NSMutableArray *names = [NSMutableArray array];
        for (NSString *a in agents) [names addObject:AgentLabel(a)];
        [self setStatusText:[NSString stringWithFormat:@"%@ %@ on it.", [names componentsJoinedByString:@", "], names.count == 1 ? @"is" : @"are"]];
      } else {
        [self setStatusText:r[@"error"]];
      }
      [self poll];
    });
  });
}

- (void)acceptFix:(NSButton *)b {
  NSArray *p = [b.identifier componentsSeparatedByString:@"|"];
  NSDictionary *r = Core(fx_accept([p[0] UTF8String], [p[1] UTF8String]));
  [self setStatusText:[r[@"ok"] boolValue] ? [NSString stringWithFormat:@"Merged %@'s fix.", AgentLabel(p[1])] : r[@"error"]];
  [self poll];
}

- (void)discardFix:(NSButton *)b {
  NSArray *p = [b.identifier componentsSeparatedByString:@"|"];
  NSDictionary *r = Core(fx_discard([p[0] UTF8String], [p[1] UTF8String]));
  [self setStatusText:[r[@"ok"] boolValue] ? [NSString stringWithFormat:@"Discarded %@'s fix and deleted its branch.", AgentLabel(p[1])] : r[@"error"]];
  [self poll];
}

- (void)speakRun:(NSButton *)b { [self speak:b.toolTip force:YES]; }

- (void)clearTalk {
  fx_clear_talk();
  [self.voice stopSpeakingAtBoundary:AVSpeechBoundaryImmediate];
  [self poll];
}

#pragma mark Voice

- (void)hotKey {
  if (self.listening) { [self stopListening:YES]; return; }
  [self showPanel];
  [self startListening];
}

- (void)toggleListening {
  if (self.listening) [self stopListening:NO];
  else [self startListening];
}

- (void)startListening {
  [self.voice stopSpeakingAtBoundary:AVSpeechBoundaryImmediate];
  [SFSpeechRecognizer requestAuthorization:^(SFSpeechRecognizerAuthorizationStatus st) {
    dispatch_async(dispatch_get_main_queue(), ^{
      if (st != SFSpeechRecognizerAuthorizationStatusAuthorized) {
        [self setStatusText:@"Allow Speech Recognition for Fix This in System Settings > Privacy & Security."];
        return;
      }
      [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL ok) {
        dispatch_async(dispatch_get_main_queue(), ^{
          if (!ok) { [self setStatusText:@"Allow the microphone for Fix This in System Settings > Privacy & Security."]; return; }
          [self beginRecognition];
        });
      }];
    });
  }];
}

- (void)beginRecognition {
  self.recognizer = [[SFSpeechRecognizer alloc] initWithLocale:NSLocale.currentLocale] ?: [[SFSpeechRecognizer alloc] initWithLocale:[NSLocale localeWithLocaleIdentifier:@"en-US"]];
  self.request = [[SFSpeechAudioBufferRecognitionRequest alloc] init];
  self.request.shouldReportPartialResults = YES;
  if (self.recognizer.supportsOnDeviceRecognition) self.request.requiresOnDeviceRecognition = YES;  // voice stays on this Mac
  self.audio = [[AVAudioEngine alloc] init];
  AVAudioInputNode *inNode = self.audio.inputNode;
  SFSpeechAudioBufferRecognitionRequest *req = self.request;
  [inNode installTapOnBus:0 bufferSize:1024 format:[inNode outputFormatForBus:0] block:^(AVAudioPCMBuffer *buf, AVAudioTime *when) { [req appendAudioPCMBuffer:buf]; }];
  [self.audio prepare];
  NSError *err = nil;
  if (![self.audio startAndReturnError:&err]) { [self setStatusText:err.localizedDescription]; return; }
  self.listening = YES;
  self.micButton.title = @"Stop";
  [self setStatusText:@"Listening… press ⌥Space again to send."];
  self.input.stringValue = @"";
  self.task = [self.recognizer recognitionTaskWithRequest:req resultHandler:^(SFSpeechRecognitionResult *res, NSError *e) {
    if (res) dispatch_async(dispatch_get_main_queue(), ^{ self.input.stringValue = res.bestTranscription.formattedString; });
  }];
}

- (void)stopListening:(BOOL)thenSend {
  if (!self.listening) return;
  self.listening = NO;
  self.micButton.title = @"Mic";
  [self.audio stop];
  [self.audio.inputNode removeTapOnBus:0];
  [self.request endAudio];
  [self setStatusText:@""];
  if (thenSend) {
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.7 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      [self.task finish];
      [self send];
    });
  }
}

- (void)speak:(NSString *)text force:(BOOL)force {
  if (!text.length || (!force && self.speakBox.state != NSControlStateValueOn) || self.listening) return;
  AVSpeechUtterance *u = [AVSpeechUtterance speechUtteranceWithString:text];
  [self.voice speakUtterance:u];
}

#pragma mark Trace

- (void)pollTrace {
  NSDictionary *t = Core(fx_trace());
  BOOL show = [t[@"all_three_started"] boolValue] && [t[@"spans"] count] > 0;
  if (show != !self.traceCard.hidden) {
    self.traceCard.hidden = !show;
    if (show && !self.traceShown) {
      // Make room the first time it appears, keeping the panel's top edge where it is.
      self.traceShown = YES;
      NSRect f = self.panel.frame, s = (self.panel.screen ?: NSScreen.mainScreen).visibleFrame;
      CGFloat h = MIN(MAX(f.size.height, 900), s.size.height - 16);
      CGFloat wdt = MAX(f.size.width, 560);
      NSRect nf = NSMakeRect(MIN(f.origin.x, NSMaxX(s) - wdt - 8), NSMaxY(f) - h, wdt, h);
      if (nf.origin.y < s.origin.y) nf.origin.y = s.origin.y;
      [self.panel setFrame:nf display:YES animate:!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion];
    }
  }
  if (!show) return;
  BOOL changed = ![t[@"spans"] isEqual:self.traceView.trace[@"spans"]] || ![t[@"run_id"] isEqual:self.traceView.trace[@"run_id"]];
  BOOL running = [t[@"running"] boolValue];
  if (!changed && !running) return;
  BOOL newRun = ![t[@"run_id"] isEqual:self.traceView.trace[@"run_id"]];
  self.traceView.trace = t;
  CGFloat h = self.traceView.contentHeight;
  CGFloat w = self.traceScroll.contentSize.width;
  [self.traceView setFrameSize:NSMakeSize(w, h)];
  self.traceHeight.constant = MIN(h, 320);
  self.traceView.needsDisplay = YES;
  if (newRun) [self.traceView scrollPoint:NSZeroPoint];  // header first
  NSDictionary *sel = [self.traceView selectedSpan];
  if (sel) [self showSpan:sel];
}

- (void)showSpan:(NSDictionary *)sp {
  if (!sp) { self.traceDetail.stringValue = @"Click a span for its detail."; return; }
  BOOL open = ![sp[@"end_ms"] isKindOfClass:NSNumber.class];
  double st = [sp[@"start_ms"] doubleValue], en = open ? [self.traceView.trace[@"now_ms"] doubleValue] : [sp[@"end_ms"] doubleValue];
  NSString *detail = [sp[@"detail"] isKindOfClass:NSString.class] ? sp[@"detail"] : @"";
  self.traceDetail.stringValue = [NSString stringWithFormat:@"%@  ·  %@  ·  %@  ·  +%@ → %@  (%@)%@%@", sp[@"label"], sp[@"kind"],
                                                            open ? @"running" : sp[@"status"], Dur(st), open ? @"now" : Dur(en), Dur(en - st),
                                                            detail.length ? @"\n" : @"", detail];
}

#pragma mark Render

- (void)poll {
  NSDictionary *s = Core(fx_snapshot());
  if (!s) return;
  self.snap = s;
  if ([s[@"version"] longLongValue] == self.version) return;
  self.version = [s[@"version"] longLongValue];
  [self render];
}

- (void)render {
  NSDictionary *s = self.snap;
  NSString *repo = [s[@"repo"] isKindOfClass:NSString.class] ? s[@"repo"] : nil;
  NSString *branch = [s[@"branch"] isKindOfClass:NSString.class] ? s[@"branch"] : nil;
  self.repoLabel.stringValue = repo ? [NSString stringWithFormat:@"%@  ·  %@", [repo stringByAbbreviatingWithTildeInPath], branch ?: @"?"] : @"No repo picked yet";
  self.repoButton.title = repo ? @"Change…" : @"Choose repo…";

  NSDictionary *signIn = s[@"sign_in"];
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i], *st = signIn[a];
    NSButton *box = self.agentBoxes[a];
    BOOL ready = [st isEqual:@"ready"];
    box.enabled = ready;
    box.title = st == nil ? [AgentLabel(a) stringByAppendingString:@" (checking…)"]
              : [st isEqual:@"missing"] ? [AgentLabel(a) stringByAppendingString:@" (not installed)"]
                                        : AgentLabel(a);
    self.signInButtons[a].hidden = ![st isEqual:@"signin"];
  }

  NSArray *models = s[@"gemini_models"];
  if (self.geminiModel.numberOfItems != (NSInteger)models.count) {
    [self.geminiModel removeAllItems];
    [self.geminiModel addItemsWithTitles:models];
  }
  [self.geminiModel selectItemWithTitle:s[@"gemini_model"]];

  for (NSView *v in [self.results.arrangedSubviews copy]) [v removeFromSuperview];
  NSArray *jobs = s[@"jobs"];
  if (!jobs.count) {
    NSString *empty = repo ? @"See a bug? Press ⌥Space and say \"fix this\", then describe it. Each agent you ticked makes its own fix on its own branch, another agent reviews it, and you accept or discard it here.\n\nSwitch to Talk to just ask the agents a question. They answer out loud."
                           : @"Pick the git repo the agents should work on to get started.";
    NSView *card = Card(@[ Label(empty, 12, NSFontWeightRegular, 0.85) ], 6);
    [self.results addArrangedSubview:card];
    [card.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
  }
  BOOL anyTalk = NO;
  for (NSDictionary *job in jobs) {
    BOOL fix = [job[@"mode"] isEqual:@"fix"];
    anyTalk |= !fix;
    NSMutableArray *views = [NSMutableArray array];
    NSString *head = [NSString stringWithFormat:@"%@  %@", fix ? @"🛠" : @"💬", job[@"text"]];
    [views addObject:Label(head, 13, NSFontWeightSemibold, 1)];
    if ([job[@"image"] isKindOfClass:NSString.class])
      [views addObject:Label([NSString stringWithFormat:@"with your screen (via %@)", job[@"screen_source"]], 10, NSFontWeightRegular, 0.5)];
    for (NSDictionary *run in job[@"runs"]) [views addObject:[self runView:run job:job]];
    NSView *card = Card(views, 8);
    [self.results addArrangedSubview:card];
    [card.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
  }
  if (anyTalk) [self.results addArrangedSubview:[self button:@"Clear conversation" action:@selector(clearTalk)]];
}

- (NSView *)runView:(NSDictionary *)run job:(NSDictionary *)job {
  NSString *agent = run[@"agent"], *state = run[@"state"];
  NSDictionary *names = @{@"queued" : @"queued", @"working" : @"working", @"reviewing" : @"in review", @"ready" : @"ready to accept",
                          @"nochange" : @"made no change", @"answered" : @"", @"failed" : @"failed", @"accepted" : @"accepted",
                          @"discarded" : @"discarded"};
  NSString *line = [NSString stringWithFormat:@"%@ · %@%@", run[@"label"], names[state] ?: state,
                                              [run[@"detail"] length] ? [@" · " stringByAppendingString:run[@"detail"]] : @""];
  if ([state isEqual:@"answered"]) line = run[@"label"];
  NSTextField *title = Label(line, 12, NSFontWeightBold, 0.95);
  NSColor *tint = [state isEqual:@"ready"] || [state isEqual:@"accepted"] ? Hex(0x00E676, 1)
                : [state isEqual:@"failed"] ? Hex(0xFF80AB, 1)
                : [state isEqual:@"working"] || [state isEqual:@"reviewing"] ? Hex(0xFFD600, 1)
                                                                              : [NSColor colorWithWhite:1 alpha:0.95];
  title.textColor = tint;
  NSMutableArray *v = [NSMutableArray arrayWithObject:title];

  NSString *reply = run[@"reply"];
  if (reply.length) [v addObject:Label(reply, 12, NSFontWeightRegular, 0.88)];
  if ([run[@"error"] isKindOfClass:NSString.class]) [v addObject:Label(run[@"error"], 11, NSFontWeightRegular, 0.7)];
  NSArray *files = run[@"files"];
  if (files.count)
    [v addObject:Label([NSString stringWithFormat:@"%@\n%@", run[@"stat"], [files componentsJoinedByString:@"\n"]], 11, NSFontWeightRegular, 0.65)];
  for (NSDictionary *rv in run[@"reviews"]) {
    NSString *t = [NSString stringWithFormat:@"Review by %@, round %@: %@\n%@", AgentLabel(rv[@"by"]), rv[@"round"], rv[@"verdict"], rv[@"notes"]];
    [v addObject:Label(t, 11, NSFontWeightRegular, 0.75)];
  }

  NSString *key = [NSString stringWithFormat:@"%@|%@", job[@"id"], agent];
  if ([state isEqual:@"ready"]) {
    NSButton *acc = [self button:@"Accept (merge)" action:@selector(acceptFix:)];
    acc.identifier = key;
    acc.keyEquivalent = @"";
    NSButton *dis = [self button:@"Discard" action:@selector(discardFix:)];
    dis.identifier = key;
    NSTextField *br = Label(run[@"branch"], 10, NSFontWeightRegular, 0.5);
    [v addObject:Row(@[ acc, dis, br ])];
  } else if ([state isEqual:@"nochange"] || [state isEqual:@"failed"]) {
    if ([run[@"branch"] isKindOfClass:NSString.class]) {
      NSButton *dis = [self button:@"Clean up" action:@selector(discardFix:)];
      dis.identifier = key;
      [v addObject:dis];
    }
  }
  if ([state isEqual:@"answered"] && reply.length) {
    NSButton *say = [self button:@"Say it again" action:@selector(speakRun:)];
    say.toolTip = reply;
    [v addObject:say];
    if (![self.spoken containsObject:key]) {
      [self.spoken addObject:key];
      [self speak:[NSString stringWithFormat:@"%@ says: %@", run[@"label"], reply] force:NO];
    }
  }
  if ([state isEqual:@"ready"] && ![self.spoken containsObject:key]) {
    [self.spoken addObject:key];
    [self speak:[NSString stringWithFormat:@"%@'s fix is ready. %@", run[@"label"], run[@"detail"]] force:NO];
  }
  NSStackView *s = [NSStackView stackViewWithViews:v];
  s.orientation = NSUserInterfaceLayoutOrientationVertical;
  s.alignment = NSLayoutAttributeLeading;
  s.spacing = 5;
  return s;
}

@end

int main(int argc, const char *argv[]) {
  @autoreleasepool {
    NSApplication *app = NSApplication.sharedApplication;
    app.activationPolicy = NSApplicationActivationPolicyAccessory;
    App *delegate = [[App alloc] init];
    app.delegate = delegate;
    [app run];
  }
  return 0;
}
