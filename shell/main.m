// Halo: the thin Objective-C AppKit shell. A menu bar icon and a floating panel with an
// animated radial gradient; microphone and speech (on-device) and spoken replies. All the work
// (screen via Freefall, agents, branches, reviews, merges) is in the Rust core, see fixcore.h.

#import <AVFoundation/AVFoundation.h>
#import <Carbon/Carbon.h>
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import <Speech/Speech.h>
#import "fixcore.h"
#import "cursors.h"

static NSString *const kAgents[] = {@"claude", @"codex", @"gemini"};
static NSString *AgentLabel(NSString *a) {
  if ([a isEqual:@"claude"]) return @"Claude";
  if ([a isEqual:@"codex"]) return @"Codex";
  if ([a isEqual:@"claude-app"]) return @"Claude app";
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

// One grid for the whole panel: 16pt panel margins and card insets, 8pt gaps, 28pt rail
// controls (24pt for small pills), 16pt card corners. Every card, lane label and stats row
// starts at the same left edge: the panel margin plus the card inset.
static const CGFloat kMargin = 16, kGap = 8, kInset = 16, kCardRadius = 16, kPanelRadius = 20;
static const CGFloat kRail = 28, kSmallPill = 24;

// The one card look (results, Watch cards and the timeline).
static void StyleCard(NSView *v) {
  v.wantsLayer = YES;
  v.layer.backgroundColor = [NSColor colorWithWhite:0 alpha:0.5].CGColor;
  v.layer.cornerRadius = kCardRadius;
  v.layer.borderWidth = 1;
  v.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.12].CGColor;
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
// Rows sit on the 8pt grid; the left padding equals a card's inset so lane labels line up
// with the text in the cards above.
static const CGFloat kTPad = 16, kTHeader = 32, kTRuler = 24, kTRow = 24;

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
  if ([agent isEqual:@"claude-app"]) return Hex(0xE040FB, 1);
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
  NSArray *order = @[ @"agent.codex", @"agent.claude", @"agent.claude-app", @"agent.gemini" ];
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

- (CGFloat)contentHeight { return kTHeader + kTRuler + self.rows.count * kTRow + 8; }

// Watch traces compare agents: each step says whether another agent did the same.
- (BOOL)watching { return [self.trace[@"run_id"] isEqual:@"watch"]; }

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

  // Header: run id (or "Watching"), what it shows, and a Running/Done (Live/Idle) pill.
  BOOL watch = [self watching];
  NSString *pill = watch ? (running ? @"Live" : @"Idle") : (running ? @"Running" : @"Done");
  NSColor *pillC = running ? Hex(0xFFD600, 1) : Hex(0x00E676, 1);
  CGFloat pw = TextWidth(pill, small) + 16;
  NSRect pr = NSMakeRect(NSMaxX(b) - kTPad - pw, 8, pw, 16);
  [[pillC colorWithAlphaComponent:0.16] setFill];
  [[NSBezierPath bezierPathWithRoundedRect:pr xRadius:8 yRadius:8] fill];
  DrawText(pill, NSInsetRect(pr, 0, 1.5), small, pillC, NSTextAlignmentCenter);
  NSString *runId = watch ? @"Watching" : [NSString stringWithFormat:@"run %@", self.trace[@"run_id"]];
  CGFloat rw = TextWidth(runId, monoB);
  DrawText(runId, NSMakeRect(kTPad, 8, rw + 2, 16), monoB, white, NSTextAlignmentLeft);
  NSString *sub = watch ? @"last 15 min · = same as another agent · ≠ only this one"
                        : [NSString stringWithFormat:@"codex · claude · gemini · %lu spans", (unsigned long)self.rows.count];
  DrawText(sub, NSMakeRect(kTPad + rw + 8, 9, NSMinX(pr) - kTPad - rw - 16, 16), small, dim, NSTextAlignmentLeft);

  // Columns: name | same/different (Watch) | bars | detail and duration.
  CGFloat w = b.size.width;
  CGFloat nameW = MIN(176, floor(w * 0.32));
  CGFloat rightW = MIN(144, floor(w * 0.26));
  CGFloat matchW = watch ? 16 : 0;
  CGFloat x0 = kTPad + nameW + 8 + matchW, x1 = w - kTPad - rightW - 8;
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
    DrawText(Tick(t), NSMakeRect(x - 30, top + 5, 60, 14), small, dim, NSTextAlignmentCenter);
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
    BOOL goal = [kind isEqual:@"goal"];
    if (goal) base = err ? Hex(0xFF5252, 1) : Hex(0xFFD600, 1);
    NSString *sym = goal ? @"flag.fill"
                  : [kind isEqual:@"screen"] ? @"eye"
                  : [kind isEqual:@"model"] ? @"cpu"
                  : [kind isEqual:@"tool"] ? @"wrench.and.screwdriver"
                  : [kind isEqual:@"io"]   ? @"doc.text"
                  : [kind isEqual:@"talk"] ? @"arrow.left.arrow.right"
                  : [label hasPrefix:@"review"] ? @"person.2" : @"person.crop.circle";
    NSImage *img = [NSImage imageWithSystemSymbolName:sym accessibilityDescription:kind];
    NSImageSymbolConfiguration *cfg = [[NSImageSymbolConfiguration configurationWithPointSize:10 weight:NSFontWeightMedium]
        configurationByApplyingConfiguration:[NSImageSymbolConfiguration configurationWithPaletteColors:@[ [(err || goal ? base : dim) colorWithAlphaComponent:alpha] ]]];
    img = [img imageWithSymbolConfiguration:cfg];
    if (img) {
      NSSize s = img.size;
      [img drawInRect:NSMakeRect(ix + (12 - s.width) / 2, y + (kTRow - s.height) / 2, s.width, s.height) fromRect:NSZeroRect
            operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
    }
    int attempt = [r[@"attempt"] intValue];
    NSString *badge = attempt > 1 ? [NSString stringWithFormat:@"×%d", attempt] : nil;
    CGFloat nx = ix + 16, nmax = kTPad + nameW - nx - (badge ? 22 : 0);
    NSColor *nameC = err || goal ? base : [NSColor colorWithWhite:1 alpha:(cached ? 0.45 : ([r[@"depth"] intValue] ? 0.85 : 1))];
    CGFloat nw = MIN(TextWidth(label, mono) + 2, MAX(nmax, 10));
    DrawText(label, NSMakeRect(nx, y + 5, nw, 14), [r[@"depth"] intValue] ? mono : monoB, nameC, NSTextAlignmentLeft);
    if (badge) {
      NSRect br = NSMakeRect(nx + nw + 3, y + 6, 19, 12);
      [[NSColor colorWithWhite:1 alpha:0.14] setFill];
      [[NSBezierPath bezierPathWithRoundedRect:br xRadius:6 yRadius:6] fill];
      DrawText(badge, NSOffsetRect(br, 0, -0.5), [NSFont monospacedSystemFontOfSize:9 weight:NSFontWeightSemibold], white, NSTextAlignmentCenter);
    }

    // Same (=) or different (≠) from the other agents.
    NSString *match = [r[@"match"] isKindOfClass:NSString.class] ? r[@"match"] : nil;
    if (watch && match) {
      BOOL same = [match isEqual:@"same"];
      NSColor *mc = same ? Hex(0x00E676, 1) : Hex(0xFFAB40, 1);
      NSRect mr = NSMakeRect(kTPad + nameW + 6, y + 5, 14, 14);
      [[mc colorWithAlphaComponent:0.18] setFill];
      [[NSBezierPath bezierPathWithOvalInRect:mr] fill];
      DrawText(same ? @"=" : @"≠", NSOffsetRect(mr, 0, 0.5), [NSFont monospacedSystemFontOfSize:10 weight:NSFontWeightBold], mc, NSTextAlignmentCenter);
    }

    // Bar (a diamond for a goal: the moment it was set).
    double st = [r[@"start_ms"] doubleValue], en = open ? now : [r[@"end_ms"] doubleValue];
    CGFloat bx = X(st), bw = MAX(3, X(en) - bx);
    if (goal) {
      NSBezierPath *d = [NSBezierPath bezierPath];
      CGFloat cy = y + kTRow / 2;
      [d moveToPoint:NSMakePoint(bx, cy - 5)];
      [d lineToPoint:NSMakePoint(bx + 5, cy)];
      [d lineToPoint:NSMakePoint(bx, cy + 5)];
      [d lineToPoint:NSMakePoint(bx - 5, cy)];
      [d closePath];
      [base setFill];
      [d fill];
      [[base colorWithAlphaComponent:0.25] setFill];
      NSRectFill(NSMakeRect(round(bx), rowsTop, 1, bottom - rowsTop));
      NSString *gd = [r[@"short"] isKindOfClass:NSString.class] ? r[@"short"] : [r[@"detail"] isKindOfClass:NSString.class] ? r[@"detail"] : @"";
      DrawText(gd, NSMakeRect(x1 + 8, y + 5, rightW, 14), small, [base colorWithAlphaComponent:0.9], NSTextAlignmentRight);
      continue;
    }
    CGFloat kindA = [kind isEqual:@"agent"] ? 0.9 : [kind isEqual:@"model"] ? 0.75 : [kind isEqual:@"tool"] ? 0.6 : 0.5;
    if (err) kindA = 0.9;
    [[base colorWithAlphaComponent:kindA * alpha * (open ? pulse : 1)] setFill];
    CGFloat bh = [kind isEqual:@"agent"] ? 10 : 8;
    [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(bx, y + (kTRow - bh) / 2, bw, bh) xRadius:bh / 2 yRadius:bh / 2] fill];

    // Detail and duration, right-aligned.
    NSString *dur = open ? @"…" : Dur(en - st);
    CGFloat dw = 46;
    DrawText(dur, NSMakeRect(w - kTPad - dw, y + 5, dw, 14), mono, [NSColor colorWithWhite:1 alpha:0.6 * alpha], NSTextAlignmentRight);
    NSString *detail = [r[@"short"] isKindOfClass:NSString.class] ? r[@"short"] : [r[@"detail"] isKindOfClass:NSString.class] ? r[@"detail"] : @"";
    DrawText(detail, NSMakeRect(x1 + 8, y + 5, rightW - dw - 4, 14), small,
             err ? [base colorWithAlphaComponent:0.9] : [NSColor colorWithWhite:1 alpha:0.6 * alpha], NSTextAlignmentRight);
  }

  // Auto-talk: a dashed line from each hand-off to its pair on the other lane.
  NSMutableDictionary *rowOf = [NSMutableDictionary dictionary];
  for (NSUInteger i = 0; i < self.rows.count; i++) rowOf[self.rows[i][@"id"]] = @(i);
  for (NSUInteger i = 0; i < self.rows.count; i++) {
    NSDictionary *r = self.rows[i];
    NSString *to = [r[@"link"] isKindOfClass:NSString.class] ? r[@"link"] : nil;
    if (!to || ![r[@"label"] hasPrefix:@"→"] || !rowOf[to]) continue;
    NSUInteger j = [rowOf[to] unsignedIntegerValue];
    CGFloat x = X([r[@"start_ms"] doubleValue]);
    CGFloat y1 = rowsTop + i * kTRow + kTRow / 2, y2 = rowsTop + j * kTRow + kTRow / 2;
    NSBezierPath *l = [NSBezierPath bezierPath];
    [l moveToPoint:NSMakePoint(x, y1)];
    [l curveToPoint:NSMakePoint(x, y2) controlPoint1:NSMakePoint(x + 14, y1) controlPoint2:NSMakePoint(x + 14, y2)];
    CGFloat dash[] = {3, 3};
    [l setLineDash:dash count:2 phase:0];
    l.lineWidth = 1.2;
    [[NSColor colorWithWhite:1 alpha:0.55] setStroke];
    [l stroke];
    CGFloat dir = y2 > y1 ? -1 : 1;
    NSBezierPath *head = [NSBezierPath bezierPath];
    [head moveToPoint:NSMakePoint(x, y2)];
    [head lineToPoint:NSMakePoint(x + 4, y2 + 5 * dir)];
    [head lineToPoint:NSMakePoint(x - 3, y2 + 4 * dir)];
    [head closePath];
    [[NSColor colorWithWhite:1 alpha:0.7] setFill];
    [head fill];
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

// A menu bar app is often not the active app, so its Edit menu may not see ⌘C/⌘V. The panel
// handles the standard edit shortcuts itself and sends them to whatever has focus.
- (BOOL)performKeyEquivalent:(NSEvent *)e {
  NSEventModifierFlags m = e.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
  NSString *k = e.charactersIgnoringModifiers.lowercaseString;
  SEL sel = NULL;
  if (m == NSEventModifierFlagCommand) {
    if ([k isEqual:@"x"]) sel = @selector(cut:);
    else if ([k isEqual:@"c"]) sel = @selector(copy:);
    else if ([k isEqual:@"v"]) sel = @selector(paste:);
    else if ([k isEqual:@"a"]) sel = @selector(selectAll:);
    else if ([k isEqual:@"z"]) sel = NSSelectorFromString(@"undo:");
  } else if (m == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && [k isEqual:@"z"]) {
    sel = NSSelectorFromString(@"redo:");
  }
  if (sel && [NSApp sendAction:sel to:nil from:self]) return YES;
  return [super performKeyEquivalent:e];
}
@end

#pragma mark - Omni-Pill composer

// The prompt composer, docked at the bottom of the panel: one rounded card over the gradient
// (attachments row when there are files, an auto-growing text view, and one bottom rail that
// carries every panel setting), with suggestion pills above it. Semantic system colors,
// resolved for the view's own appearance, so it reads in light and dark. 8pt grid; every rail
// item is 28pt tall and centred on one line.

static NSImage *Symbol(NSString *name, CGFloat size, NSFontWeight w, NSString *desc) {
  NSImage *i = [NSImage imageWithSystemSymbolName:name accessibilityDescription:desc];
  return [i imageWithSymbolConfiguration:[NSImageSymbolConfiguration configurationWithPointSize:size weight:w]];
}

// "label ⌄" for a menu pill, truncated in the middle so the chevron always shows.
static NSAttributedString *PillTitle(NSString *label, BOOL chevron) {
  NSMutableParagraphStyle *p = [[NSMutableParagraphStyle alloc] init];
  p.lineBreakMode = NSLineBreakByTruncatingMiddle;
  p.alignment = NSTextAlignmentCenter;
  NSDictionary *at = @{NSFontAttributeName : [NSFont systemFontOfSize:12 weight:NSFontWeightMedium],
                       NSForegroundColorAttributeName : NSColor.labelColor, NSParagraphStyleAttributeName : p};
  NSMutableAttributedString *t = [[NSMutableAttributedString alloc] initWithString:label attributes:at];
  if (chevron) {
    [t appendAttributedString:[[NSAttributedString alloc] initWithString:@" " attributes:at]];
    NSTextAttachment *a = [[NSTextAttachment alloc] init];
    NSImage *ci = [Symbol(@"chevron.down", 8, NSFontWeightSemibold, nil)
        imageWithSymbolConfiguration:[NSImageSymbolConfiguration configurationWithPaletteColors:@[ NSColor.secondaryLabelColor ]]];
    a.image = ci;
    a.bounds = NSMakeRect(0, 1, ci.size.width, ci.size.height);
    NSMutableAttributedString *c = [[NSAttributedString attributedStringWithAttachment:a] mutableCopy];
    [c addAttribute:NSParagraphStyleAttributeName value:p range:NSMakeRange(0, c.length)];
    [t appendAttributedString:c];
  }
  return t;
}

// Text view with a placeholder, focus callbacks (the card draws the focus ring) and the
// modifiers of the key being handled (Shift-Return).
@interface ComposerTextView : NSTextView
@property(copy) NSString *placeholder;
@property(copy) void (^onFocus)(BOOL focused);
@property NSEventModifierFlags keyModifiers;
@end
@implementation ComposerTextView
- (BOOL)becomeFirstResponder {
  BOOL ok = [super becomeFirstResponder];
  if (ok && self.onFocus) self.onFocus(YES);
  return ok;
}
- (BOOL)resignFirstResponder {
  BOOL ok = [super resignFirstResponder];
  if (ok && self.onFocus) self.onFocus(NO);
  return ok;
}
- (void)keyDown:(NSEvent *)e {
  self.keyModifiers = e.modifierFlags;
  [super keyDown:e];
  self.keyModifiers = 0;
}
- (void)drawRect:(NSRect)r {
  [super drawRect:r];
  if (self.string.length == 0 && !self.hasMarkedText && self.placeholder.length) {
    NSPoint o = self.textContainerOrigin;
    [self.placeholder drawAtPoint:NSMakePoint(o.x + self.textContainer.lineFragmentPadding, o.y)
                   withAttributes:@{NSFontAttributeName : self.font, NSForegroundColorAttributeName : NSColor.placeholderTextColor}];
  }
}
@end

// The card: 16pt corners, 1pt separator border, accent border and soft accent glow when focused.
@interface ComposerCard : NSView
@property(nonatomic) BOOL focused;
@end
@implementation ComposerCard
- (BOOL)wantsUpdateLayer { return YES; }
- (void)setFocused:(BOOL)f { _focused = f; self.needsDisplay = YES; }
- (void)updateLayer {
  CALayer *l = self.layer;
  l.cornerRadius = 16;
  l.backgroundColor = [NSColor.windowBackgroundColor colorWithAlphaComponent:0.94].CGColor;
  l.borderWidth = 1;
  NSColor *accent = NSColor.controlAccentColor;
  l.borderColor = (self.focused ? [accent colorWithAlphaComponent:0.8] : NSColor.separatorColor).CGColor;
  l.shadowColor = accent.CGColor;
  l.shadowOffset = CGSizeZero;
  l.shadowRadius = 5;
  l.shadowOpacity = self.focused ? 0.55 : 0;
  l.masksToBounds = NO;
}
@end

// A borderless button drawn as a rounded-full pill (or a circle when icon-only) on a layer.
// `on` makes it a toggle: accent tint and fill, exposed as a checkbox (or radio) with its state.
@interface PillButton : NSButton
@property(nonatomic) NSColor *fill, *stroke;
@property CGFloat padX, height, maxWidth;
@property(nonatomic) BOOL on;
@property(nonatomic) BOOL toggle;           // a checkbox-style toggle
@property(nonatomic) BOOL radio;            // one of a set (the Fix / Talk pill)
@end
@implementation PillButton
+ (instancetype)pill:(NSString *)title symbol:(NSString *)sym target:(id)t action:(SEL)a {
  PillButton *b = [self buttonWithTitle:title ?: @"" target:t action:a];
  b.bordered = NO;
  b.wantsLayer = YES;
  b.padX = 10;
  b.height = kRail;
  b.font = [NSFont systemFontOfSize:12 weight:NSFontWeightMedium];
  b.contentTintColor = NSColor.secondaryLabelColor;
  if (sym) {
    b.image = Symbol(sym, 12, NSFontWeightMedium, nil);
    b.imagePosition = title.length ? NSImageLeading : NSImageOnly;
    b.imageHugsTitle = YES;
  }
  b.translatesAutoresizingMaskIntoConstraints = NO;
  [b setContentHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationVertical];
  return b;
}
- (void)setFill:(NSColor *)f { _fill = f; [self applyColors]; }
- (void)setStroke:(NSColor *)s { _stroke = s; [self applyColors]; }
- (void)setOn:(BOOL)on {
  _on = on;
  if (self.toggle) {
    self.contentTintColor = on ? NSColor.controlAccentColor : NSColor.secondaryLabelColor;
    self.fill = on ? [NSColor.controlAccentColor colorWithAlphaComponent:0.16] : nil;
  } else if (self.radio) {
    self.contentTintColor = on ? NSColor.whiteColor : NSColor.secondaryLabelColor;
    self.fill = on ? NSColor.controlAccentColor : nil;
  }
  NSAccessibilityPostNotification(self, NSAccessibilityValueChangedNotification);
}
- (void)applyColors {
  [self.effectiveAppearance performAsCurrentDrawingAppearance:^{
    self.layer.backgroundColor = self.fill.CGColor;
    self.layer.borderColor = self.stroke.CGColor;
    self.layer.borderWidth = self.stroke ? 1 : 0;
  }];
}
- (void)viewDidChangeEffectiveAppearance { [super viewDidChangeEffectiveAppearance]; [self applyColors]; }
- (void)layout {
  [super layout];
  self.layer.cornerRadius = self.bounds.size.height / 2;
  [self applyColors];
}
- (NSSize)intrinsicContentSize {
  if (self.imagePosition == NSImageOnly) return NSMakeSize(self.height, self.height);
  NSSize s = [super intrinsicContentSize];
  CGFloat w = ceil(s.width) + self.padX * 2;
  return NSMakeSize(self.maxWidth > 0 ? MIN(w, self.maxWidth) : w, self.height);
}
// The drawn pill is the frame, so layout must size the frame itself: no alignment insets
// (NSButton adds some around images, which made icon pills taller than the rail).
- (NSEdgeInsets)alignmentRectInsets { return NSEdgeInsetsZero; }
- (NSRect)focusRingMaskBounds { return self.bounds; }
- (void)drawFocusRingMask {
  CGFloat r = self.bounds.size.height / 2;
  [[NSBezierPath bezierPathWithRoundedRect:self.bounds xRadius:r yRadius:r] fill];
}
- (NSAccessibilityRole)accessibilityRole {
  if (self.toggle) return NSAccessibilityCheckBoxRole;
  if (self.radio) return NSAccessibilityRadioButtonRole;
  return [super accessibilityRole];
}
- (id)accessibilityValue { return (self.toggle || self.radio) ? @(self.on) : [super accessibilityValue]; }
@end

@interface Composer : NSStackView <NSTextViewDelegate>
@property(copy) void (^onSubmit)(void);
@property(copy) void (^onMic)(void);
@property(copy) void (^onSuggestion)(NSString *mode);
@property(readonly) ComposerTextView *textView;
@property(nonatomic) BOOL listening, busy;
@property(copy) NSString *scope;  // all-web, academic, code-docs, workspace
@property BOOL deep;
@property(nonatomic) NSMutableArray<NSString *> *attachments;
@property ComposerCard *card;
@property NSStackView *attachRow, *rail, *suggestionRow;
@property NSScrollView *textScroll;
@property NSLayoutConstraint *textHeight;
@property PillButton *attachButton, *micButton, *submitButton;
@property(copy) NSString *text;
- (void)setLeading:(NSArray<NSView *> *)leading trailing:(NSArray<NSView *> *)trailing;
- (void)setSuggestions:(NSArray<NSArray<NSString *> *> *)suggestions;
- (NSDictionary *)payload;
- (void)clear;
- (void)focus;
@end

@implementation Composer
@synthesize textView = _textView;

- (instancetype)init {
  if ((self = [super initWithFrame:NSZeroRect])) {
    self.orientation = NSUserInterfaceLayoutOrientationVertical;
    self.alignment = NSLayoutAttributeLeading;  // suggestions start at the card's left edge
    self.spacing = kGap;
    self.attachments = [NSMutableArray array];
    _scope = @"all-web";
    [self build];
  }
  return self;
}

- (void)build {
  // Attachments: removable chips, only when there are files.
  self.attachRow = [[NSStackView alloc] init];
  self.attachRow.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  self.attachRow.spacing = 8;
  self.attachRow.hidden = YES;
  [self.attachRow setClippingResistancePriority:NSLayoutPriorityDefaultLow forOrientation:NSLayoutConstraintOrientationHorizontal];

  // Prompt: grows from 2 lines to 160pt, then scrolls.
  ComposerTextView *tv = [[ComposerTextView alloc] initWithFrame:NSMakeRect(0, 0, 380, 44)];
  _textView = tv;
  tv.placeholder = @"Ask anything...";
  tv.font = [NSFont systemFontOfSize:14];
  tv.textColor = NSColor.labelColor;
  tv.drawsBackground = NO;
  tv.richText = NO;
  tv.importsGraphics = NO;
  tv.allowsUndo = YES;
  tv.automaticQuoteSubstitutionEnabled = NO;
  tv.automaticDashSubstitutionEnabled = NO;
  tv.textContainerInset = NSMakeSize(4, 4);
  tv.verticallyResizable = YES;
  tv.horizontallyResizable = NO;
  tv.autoresizingMask = NSViewWidthSizable;
  tv.minSize = NSMakeSize(0, 0);
  tv.maxSize = NSMakeSize(CGFLOAT_MAX, CGFLOAT_MAX);
  tv.textContainer.widthTracksTextView = YES;
  tv.delegate = self;
  tv.accessibilityLabel = @"Prompt";
  tv.accessibilityHelp = @"Return sends, Shift-Return adds a line.";
  __weak Composer *weakSelf = self;
  tv.onFocus = ^(BOOL f) { weakSelf.card.focused = f; };
  self.textScroll = [[NSScrollView alloc] init];
  self.textScroll.drawsBackground = NO;
  self.textScroll.borderType = NSNoBorder;
  self.textScroll.hasVerticalScroller = YES;
  self.textScroll.autohidesScrollers = YES;
  self.textScroll.documentView = tv;
  self.textScroll.translatesAutoresizingMaskIntoConstraints = NO;
  self.textHeight = [self.textScroll.heightAnchor constraintEqualToConstant:[self minTextHeight]];
  self.textHeight.active = YES;

  // The rail's own items; the panel adds its settings around them (setLeading:trailing:).
  self.attachButton = [PillButton pill:nil symbol:@"paperclip" target:self action:@selector(attach)];
  self.attachButton.accessibilityLabel = @"Attach files";
  self.attachButton.toolTip = @"Attach files";

  self.micButton = [PillButton pill:nil symbol:@"mic" target:self action:@selector(mic)];
  self.micButton.accessibilityLabel = @"Voice input";
  self.micButton.toolTip = @"Dictate (⌥Space to talk and send)";

  self.submitButton = [PillButton pill:nil symbol:@"arrow.right" target:self action:@selector(submit)];
  self.submitButton.image = Symbol(@"arrow.right", 13, NSFontWeightBold, nil);
  self.submitButton.fill = NSColor.controlAccentColor;
  self.submitButton.contentTintColor = NSColor.whiteColor;
  self.submitButton.accessibilityLabel = @"Send";
  self.submitButton.toolTip = @"Send (Return)";

  self.rail = [[NSStackView alloc] init];
  self.rail.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  self.rail.alignment = NSLayoutAttributeCenterY;
  self.rail.spacing = 8;
  self.rail.distribution = NSStackViewDistributionFill;
  [self setLeading:@[] trailing:@[]];

  NSStackView *inner = [NSStackView stackViewWithViews:@[ self.attachRow, self.textScroll, self.rail ]];
  inner.orientation = NSUserInterfaceLayoutOrientationVertical;
  inner.alignment = NSLayoutAttributeLeading;
  inner.spacing = 8;
  inner.edgeInsets = NSEdgeInsetsMake(8, 8, 8, 8);
  inner.detachesHiddenViews = YES;
  inner.translatesAutoresizingMaskIntoConstraints = NO;

  self.card = [[ComposerCard alloc] init];
  self.card.wantsLayer = YES;
  self.card.translatesAutoresizingMaskIntoConstraints = NO;
  [self.card addSubview:inner];
  [NSLayoutConstraint activateConstraints:@[
    [inner.leadingAnchor constraintEqualToAnchor:self.card.leadingAnchor],
    [inner.trailingAnchor constraintEqualToAnchor:self.card.trailingAnchor],
    [inner.topAnchor constraintEqualToAnchor:self.card.topAnchor],
    [inner.bottomAnchor constraintEqualToAnchor:self.card.bottomAnchor],
    [self.textScroll.widthAnchor constraintEqualToAnchor:inner.widthAnchor constant:-16],
    [self.rail.widthAnchor constraintEqualToAnchor:inner.widthAnchor constant:-16],
    [self.attachRow.widthAnchor constraintLessThanOrEqualToAnchor:inner.widthAnchor constant:-16],
  ]];
  // Clicking the card's empty space focuses the prompt.
  [self.card addGestureRecognizer:[[NSClickGestureRecognizer alloc] initWithTarget:self action:@selector(focus)]];

  // Suggestions, above the card: fill and focus the prompt (and pick the mode).
  self.suggestionRow = [[NSStackView alloc] init];
  self.suggestionRow.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  self.suggestionRow.spacing = kGap;
  [self setSuggestions:@[ @[ @"Fix the bug on my screen", @"fix" ], @[ @"Explain this repo", @"talk" ], @[ @"Find flaky tests", @"talk" ] ]];

  [self addArrangedSubview:self.suggestionRow];
  [self addArrangedSubview:self.card];
  [self.card.widthAnchor constraintEqualToAnchor:self.widthAnchor].active = YES;
  [self refresh];
}

// Suggestion pills: { text, mode } pairs.
- (void)setSuggestions:(NSArray<NSArray<NSString *> *> *)suggestions {
  for (NSView *v in [self.suggestionRow.arrangedSubviews copy]) [v removeFromSuperview];
  for (NSArray *s in suggestions) {
    PillButton *p = [PillButton pill:s[0] symbol:nil target:self action:@selector(pickSuggestion:)];
    p.font = [NSFont systemFontOfSize:11];
    p.height = kSmallPill;
    p.fill = [NSColor.windowBackgroundColor colorWithAlphaComponent:0.55];
    p.stroke = NSColor.separatorColor;
    p.contentTintColor = NSColor.secondaryLabelColor;
    p.identifier = s[1];
    p.accessibilityLabel = [NSString stringWithFormat:@"Suggestion: %@", s[0]];
    [self.suggestionRow addArrangedSubview:p];
  }
}

// Rail: leading items, then Attach, a flexible gap, trailing items, mic and submit.
- (void)setLeading:(NSArray<NSView *> *)leading trailing:(NSArray<NSView *> *)trailing {
  for (NSView *v in [self.rail.arrangedSubviews copy]) [v removeFromSuperview];
  NSView *gap = [[NSView alloc] init];
  [gap setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  [gap setContentCompressionResistancePriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  NSMutableArray *all = [NSMutableArray arrayWithArray:leading];
  [all addObjectsFromArray:@[ self.attachButton, gap ]];
  [all addObjectsFromArray:trailing];
  [all addObjectsFromArray:@[ self.micButton, self.submitButton ]];
  for (NSView *v in all) {
    [self.rail addArrangedSubview:v];
    if (v != gap) [v.heightAnchor constraintEqualToConstant:kRail].active = YES;
  }
  // 8pt between groups, 4pt inside the icon cluster on the right.
  NSMutableArray *cluster = [NSMutableArray arrayWithArray:trailing.count > 1 ? [trailing subarrayWithRange:NSMakeRange(1, trailing.count - 1)] : @[]];
  [cluster addObject:self.micButton];
  for (NSView *v in cluster) [self.rail setCustomSpacing:4 afterView:v];
}

- (CGFloat)lineHeight { return [self.textView.layoutManager defaultLineHeightForFont:self.textView.font]; }
- (CGFloat)minTextHeight { return ceil(2 * [self lineHeight] + 2 * self.textView.textContainerInset.height); }

- (NSString *)text { return self.textView.string; }
- (void)setText:(NSString *)t {
  self.textView.string = t ?: @"";
  [self.textView setSelectedRange:NSMakeRange(self.textView.string.length, 0)];
  [self refresh];
}

- (BOOL)hasText {
  return [self.textView.string stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length > 0;
}

// Height follows the text (2 lines to 160pt); submit is 40% until there is text.
- (void)refresh {
  NSTextView *tv = self.textView;
  [tv.layoutManager ensureLayoutForTextContainer:tv.textContainer];
  CGFloat used = [tv.layoutManager usedRectForTextContainer:tv.textContainer].size.height + 2 * tv.textContainerInset.height;
  CGFloat h = MIN(MAX(ceil(used), [self minTextHeight]), 160);
  if (h != self.textHeight.constant) {
    BOOL still = NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
      ctx.duration = still ? 0 : 0.12;
      ctx.allowsImplicitAnimation = YES;
      self.textHeight.animator.constant = h;
      [self.window.contentView layoutSubtreeIfNeeded];
    }];
  }
  if (used > 160) [tv scrollRangeToVisible:tv.selectedRange];
  self.submitButton.alphaValue = ([self hasText] && !self.busy) ? 1.0 : 0.4;
  tv.needsDisplay = YES;
}

- (void)textDidChange:(NSNotification *)n { [self refresh]; }

// Return sends; Shift-Return adds a line; Return while composing (IME) commits the text.
- (BOOL)textView:(NSTextView *)tv doCommandBySelector:(SEL)sel {
  if (sel == @selector(insertNewline:) || sel == @selector(insertLineBreak:)) {
    if (tv.hasMarkedText) return NO;
    if ((self.textView.keyModifiers & NSEventModifierFlagShift) || sel == @selector(insertLineBreak:)) {
      [tv insertNewlineIgnoringFieldEditor:nil];
      return YES;
    }
    [self submit];
    return YES;
  }
  return NO;
}

- (void)submit {
  if ((![self hasText] || self.busy) && !self.listening) return;
  if (self.onSubmit) self.onSubmit();
}

- (NSDictionary *)payload {
  return @{
    @"query" : [self.text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet],
    @"scope" : self.scope,
    @"deepSearch" : @(self.deep),
    @"attachments" : [self.attachments copy],
  };
}

- (void)clear {
  self.text = @"";
  [self.attachments removeAllObjects];
  [self renderAttachments];
}

- (void)focus { [self.window makeFirstResponder:self.textView]; }

- (void)setBusy:(BOOL)b {
  _busy = b;
  [self refresh];
}

- (void)setListening:(BOOL)l {
  _listening = l;
  self.micButton.image = Symbol(l ? @"mic.fill" : @"mic", 12, NSFontWeightMedium, nil);
  self.micButton.fill = l ? [NSColor.systemRedColor colorWithAlphaComponent:0.18] : nil;
  self.micButton.contentTintColor = l ? NSColor.systemRedColor : NSColor.secondaryLabelColor;
  self.micButton.accessibilityLabel = l ? @"Stop listening" : @"Voice input";
}

- (void)mic {
  if (self.onMic) self.onMic();
}

#pragma mark Attachments

- (void)attach {
  NSOpenPanel *op = [NSOpenPanel openPanel];
  op.canChooseFiles = YES;
  op.canChooseDirectories = YES;
  op.allowsMultipleSelection = YES;
  op.prompt = @"Attach";
  op.message = @"Attach files for the agents to read.";
  NSWindowLevel level = self.window.level;
  self.window.level = NSNormalWindowLevel;
  [NSApp activateIgnoringOtherApps:YES];
  if ([op runModal] == NSModalResponseOK) {
    for (NSURL *u in op.URLs)
      if (![self.attachments containsObject:u.path]) [self.attachments addObject:u.path];
    [self renderAttachments];
  }
  self.window.level = level;
  [self.window makeKeyAndOrderFront:nil];
  [self focus];
}

- (void)renderAttachments {
  for (NSView *v in [self.attachRow.arrangedSubviews copy]) [v removeFromSuperview];
  for (NSUInteger i = 0; i < self.attachments.count; i++) {
    NSString *name = self.attachments[i].lastPathComponent;
    NSString *shown = name.length > 22 ? [[name substringToIndex:20] stringByAppendingString:@"…"] : name;
    PillButton *chip = [PillButton pill:shown symbol:@"xmark" target:self action:@selector(removeAttachment:)];
    chip.image = Symbol(@"xmark", 8, NSFontWeightBold, nil);
    chip.imagePosition = NSImageTrailing;
    chip.font = [NSFont systemFontOfSize:11 weight:NSFontWeightMedium];
    chip.height = kSmallPill;
    chip.padX = 8;
    chip.fill = NSColor.quaternaryLabelColor;
    chip.stroke = NSColor.separatorColor;
    chip.contentTintColor = NSColor.labelColor;
    chip.tag = (NSInteger)i;
    chip.toolTip = self.attachments[i];
    chip.accessibilityLabel = [NSString stringWithFormat:@"Remove %@", name];
    [self.attachRow addArrangedSubview:chip];
  }
  self.attachRow.hidden = self.attachments.count == 0;
}

- (void)removeAttachment:(NSButton *)b {
  if (b.tag >= 0 && b.tag < (NSInteger)self.attachments.count) [self.attachments removeObjectAtIndex:b.tag];
  [self renderAttachments];
  [self focus];
}

#pragma mark Suggestions

- (void)pickSuggestion:(NSButton *)b {
  if (self.onSuggestion) self.onSuggestion(b.identifier);
  self.text = b.title;
  [self focus];
}

@end

#pragma mark - App

static NSString *const kScopeIds[] = {@"all-web", @"academic", @"code-docs", @"workspace"};
static NSString *const kScopeLabels[] = {@"All Web", @"Academic", @"Code & Docs", @"Workspace"};
static NSString *const kScopeIcons[] = {@"globe", @"graduationcap", @"chevron.left.forwardslash.chevron.right", @"folder"};

static NSInteger ScopeIndex(NSString *s) {
  for (int i = 0; i < 4; i++) if ([kScopeIds[i] isEqual:s]) return i;
  return 0;
}

@interface App : NSObject <NSApplicationDelegate, NSMenuDelegate, NSTextFieldDelegate>
- (void)buildMainMenu;
- (void)snapshotTo:(NSString *)dir;
@property NSStatusItem *item;
@property FXPanel *panel;
@property NSTextField *status;
@property Composer *composer;
// The panel's settings, all on the composer's rail.
@property NSStackView *convBox;
@property BOOL autoOn;
@property CFTimeInterval lastQuietPoll;
@property NSString *convSig;
@property PillButton *repoPill, *agentsPill, *fixPill, *talkPill, *watchPill, *screenToggle, *speakToggle;
@property NSMutableSet<NSString *> *agentsOn;  // ticked agents; only signed-in ones are sent
@property(copy) NSString *mode;                // fix, talk or watch
// Watch mode: the newest fx_watch answer, the cards' last text (to rebuild only on change).
@property NSDictionary *watchSnap;
@property NSString *watchSig;
@property BOOL watchBusy, watchRepoOnly;
// Help: suggestion cards (kept across refreshes so typing in one is never lost), the person's
// edits to their messages, and notes such as "allow typing in Freefall".
@property NSStackView *suggestBox;
@property NSString *suggestSig;
@property NSMutableDictionary<NSNumber *, NSString *> *edits, *suggestNotes;
@property NSMutableDictionary<NSNumber *, NSArray *> *goalAgents;
@property(strong) ACCursors *cursors;  // agent pointers over code editors
@property(strong) NSPanel *brief;       // the small menu bar box: one line, Return sends
@property(strong) NSTextField *briefField;
@property(strong) NSTextField *briefStatus;
@property(copy) NSString *briefJob;
@property(copy) NSArray *lastCursors;
@property(strong) NSRunningApplication *lastEditorApp;  // the app in front before Halo's box opened
@property BOOL cursorsBusy;
@property BOOL snapshotting;  // `--snapshot`: building views for the layout check only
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

// An app menu (Quit) and the standard Edit menu, so ⌘X ⌘C ⌘V ⌘A ⌘Z ⇧⌘Z reach the text fields.
- (void)buildMainMenu {
  NSMenu *bar = [[NSMenu alloc] init];
  NSMenuItem *appItem = [[NSMenuItem alloc] init];
  NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"Halo"];
  [appMenu addItemWithTitle:@"Show Halo" action:@selector(showPanel) keyEquivalent:@""].target = self;
  [appMenu addItem:NSMenuItem.separatorItem];
  [appMenu addItemWithTitle:@"Quit Halo" action:@selector(terminate:) keyEquivalent:@"q"];
  appItem.submenu = appMenu;
  [bar addItem:appItem];
  NSMenuItem *editItem = [[NSMenuItem alloc] init];
  NSMenu *edit = [[NSMenu alloc] initWithTitle:@"Edit"];
  [edit addItemWithTitle:@"Undo" action:NSSelectorFromString(@"undo:") keyEquivalent:@"z"];
  NSMenuItem *redo = [edit addItemWithTitle:@"Redo" action:NSSelectorFromString(@"redo:") keyEquivalent:@"z"];
  redo.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagShift;
  [edit addItem:NSMenuItem.separatorItem];
  [edit addItemWithTitle:@"Cut" action:@selector(cut:) keyEquivalent:@"x"];
  [edit addItemWithTitle:@"Copy" action:@selector(copy:) keyEquivalent:@"c"];
  [edit addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
  [edit addItemWithTitle:@"Select All" action:@selector(selectAll:) keyEquivalent:@"a"];
  editItem.submenu = edit;
  [bar addItem:editItem];
  NSApp.mainMenu = bar;
}

// Opening Halo again (Finder, Spotlight, Dock) brings the panel back.
- (BOOL)applicationShouldHandleReopen:(NSApplication *)app hasVisibleWindows:(BOOL)visible {
  if (!self.brief.isVisible) [self toggleBrief];  // the brief box, not the big panel
  return YES;
}

- (void)applicationDidFinishLaunching:(NSNotification *)n {
  gApp = self;
  [self buildMainMenu];
  self.spoken = [NSMutableSet set];
  self.edits = [NSMutableDictionary dictionary];
  self.suggestNotes = [NSMutableDictionary dictionary];
  self.goalAgents = [NSMutableDictionary dictionary];
  self.agentsOn = [NSMutableSet setWithObjects:@"claude", @"codex", @"gemini", nil];
  self.voice = [[AVSpeechSynthesizer alloc] init];
  self.version = -1;

  self.item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
  self.item.button.image = [NSImage imageWithSystemSymbolName:@"circle.dashed" accessibilityDescription:@"Halo"];
  self.item.button.toolTip = @"Halo";
  self.item.button.target = self;
  self.item.button.action = @selector(statusClick);
  [self.item.button sendActionOn:NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp];

  self.autoOn = YES;
  [self buildPanel];
  self.snap = Core(fx_init());
  [self render];
  [NSTimer scheduledTimerWithTimeInterval:0.5 target:self selector:@selector(poll) userInfo:nil repeats:YES];
  [NSTimer scheduledTimerWithTimeInterval:30 target:self selector:@selector(recheckSignIn) userInfo:nil repeats:YES];
  [NSTimer scheduledTimerWithTimeInterval:0.2 target:self selector:@selector(pollTrace) userInfo:nil repeats:YES];
  [NSTimer scheduledTimerWithTimeInterval:1.0 target:self selector:@selector(pollWatch) userInfo:nil repeats:YES];
  self.cursors = [[ACCursors alloc] init];
  [NSUserDefaults.standardUserDefaults registerDefaults:@{@"agentCursors" : @YES, @"agentsDriveEditor" : @YES}];
  [NSTimer scheduledTimerWithTimeInterval:1.0 target:self selector:@selector(pollCursors) userInfo:nil repeats:YES];
  // Between polls the pointers keep moving on their own clocks.
  [NSTimer scheduledTimerWithTimeInterval:0.25 repeats:YES block:^(NSTimer *t) {
    if (self.lastCursors.count && !self.cursorsBusy && [NSUserDefaults.standardUserDefaults boolForKey:@"agentCursors"]) [self.cursors apply:self.lastCursors];
  }];

  // ⌥Space: show the panel and listen; press again to send.
  EventTypeSpec spec = {kEventClassKeyboard, kEventHotKeyPressed};
  InstallApplicationEventHandler(&HotKeyHandler, 1, &spec, NULL, NULL);
  EventHotKeyRef ref;
  EventHotKeyID hid = {'FXTS', 1};
  RegisterEventHotKey(kVK_Space, optionKey, hid, GetApplicationEventTarget(), 0, &ref);

  // The menu bar brief box; the big panel only on request.
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.6 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ [self toggleBrief]; });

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
  self.composer.text = text;
  self.screenToggle.on = NO;
  [self switchMode:@"fix"];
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

// One line of text that never wraps; if the panel is ever too narrow it ends in "…" and the
// tooltip has all of it.
static NSTextField *Line(NSString *s, CGFloat size, NSFontWeight w, CGFloat alpha) {
  NSTextField *t = [NSTextField labelWithString:s ?: @""];
  t.font = [NSFont systemFontOfSize:size weight:w];
  t.textColor = [NSColor colorWithWhite:1 alpha:alpha];
  t.lineBreakMode = NSLineBreakByTruncatingTail;
  t.toolTip = s;
  [t setContentCompressionResistancePriority:NSLayoutPriorityDefaultLow forOrientation:NSLayoutConstraintOrientationHorizontal];
  return t;
}

static NSView *Card(NSArray<NSView *> *views, CGFloat spacing) {
  NSStackView *s = [NSStackView stackViewWithViews:views];
  s.orientation = NSUserInterfaceLayoutOrientationVertical;
  s.alignment = NSLayoutAttributeLeading;
  s.spacing = spacing;
  s.edgeInsets = NSEdgeInsetsMake(kInset, kInset, kInset, kInset);
  StyleCard(s);
  // Wrapping text and stacked rows fill the card's width (less its insets), so nothing runs
  // past the right edge.
  for (NSView *v in views)
    if ([v isKindOfClass:NSTextField.class] || ([v isKindOfClass:NSStackView.class] && ((NSStackView *)v).orientation == NSUserInterfaceLayoutOrientationVertical))
      [v.widthAnchor constraintEqualToAnchor:s.widthAnchor constant:-2 * kInset].active = YES;
  return s;
}

static NSStackView *Row(NSArray<NSView *> *views) {
  NSStackView *s = [NSStackView stackViewWithViews:views];
  s.orientation = NSUserInterfaceLayoutOrientationHorizontal;
  s.spacing = kGap;
  s.alignment = NSLayoutAttributeCenterY;
  return s;
}

// A small pill button (24pt) for actions inside cards and the header.
static PillButton *SmallPill(NSString *title, NSString *symbol, id target, SEL action) {
  PillButton *p = [PillButton pill:title symbol:symbol target:target action:action];
  p.height = kSmallPill;
  p.padX = 10;
  p.font = [NSFont systemFontOfSize:11 weight:NSFontWeightMedium];
  p.fill = NSColor.quaternaryLabelColor;
  p.stroke = NSColor.separatorColor;
  p.contentTintColor = NSColor.labelColor;
  [p.heightAnchor constraintEqualToConstant:kSmallPill].active = YES;
  [p setContentHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];
  [p setContentCompressionResistancePriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];
  return p;
}

static NSView *FlexSpace(void) {
  NSView *v = [[NSView alloc] init];
  [v setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  [v setContentCompressionResistancePriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
  return v;
}

- (NSButton *)button:(NSString *)title action:(SEL)sel {
  NSButton *b = [NSButton buttonWithTitle:title target:self action:sel];
  b.bezelStyle = NSBezelStyleRounded;
  b.controlSize = NSControlSizeSmall;
  b.font = [NSFont systemFontOfSize:12];
  return b;
}

- (PillButton *)menuPill:(NSString *)symbol action:(SEL)sel maxWidth:(CGFloat)w {
  PillButton *p = [PillButton pill:@"…" symbol:symbol target:self action:sel];
  p.fill = NSColor.quaternaryLabelColor;
  p.stroke = NSColor.separatorColor;
  p.maxWidth = w;
  p.padX = 10;
  [p setContentCompressionResistancePriority:NSLayoutPriorityDefaultLow forOrientation:NSLayoutConstraintOrientationHorizontal];
  return p;
}

- (PillButton *)iconToggle:(NSString *)symbol label:(NSString *)label tip:(NSString *)tip action:(SEL)sel {
  PillButton *t = [PillButton pill:nil symbol:symbol target:self action:sel];
  t.toggle = YES;
  t.on = YES;
  t.accessibilityLabel = label;
  t.toolTip = tip;
  return t;
}

- (void)buildPanel {
  NSRect frame = NSMakeRect(0, 0, 576, 720);
  self.panel = [[FXPanel alloc] initWithContentRect:frame
                                          styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel | NSWindowStyleMaskResizable
                                            backing:NSBackingStoreBuffered
                                              defer:NO];
  self.panel.level = NSFloatingWindowLevel;
  // Panels hide when their app loses focus by default, so switching to another app (System
  // Settings to allow a permission, the agent you're watching) made Halo vanish. Stay put.
  self.panel.hidesOnDeactivate = NO;
  self.panel.opaque = NO;
  self.panel.backgroundColor = NSColor.clearColor;
  self.panel.hasShadow = YES;
  self.panel.movableByWindowBackground = YES;
  self.panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
  self.panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
  self.panel.minSize = NSMakeSize(576, 520);

  GradientView *bg = [[GradientView alloc] initWithFrame:frame];
  bg.layer.cornerRadius = kPanelRadius;
  bg.layer.masksToBounds = YES;
  self.panel.contentView = bg;

  // Header
  NSTextField *title = Label(@"Halo", 20, NSFontWeightBold, 1);
  title.selectable = NO;
  NSTextField *hint = Label(@"⌥Space to talk", 11, NSFontWeightRegular, 0.6);
  hint.selectable = NO;
  PillButton *close = SmallPill(@"Hide", nil, self, @selector(hidePanel));
  close.accessibilityLabel = @"Hide panel";
  NSStackView *header = Row(@[ title, hint, FlexSpace(), close ]);
  header.alignment = NSLayoutAttributeFirstBaseline;
  [header.heightAnchor constraintEqualToConstant:kRail].active = YES;

  // The composer, with every setting on its rail:
  //   repo ⌄ · agents ⌄ (agents, Gemini model, scope, Deep) · Attach … Fix|Talk|Watch · screen · speak · mic · →
  self.composer = [[Composer alloc] init];
  self.composer.translatesAutoresizingMaskIntoConstraints = NO;
  __weak App *weakApp = self;
  self.composer.onSubmit = ^{ [weakApp send]; };
  self.composer.onMic = ^{ [weakApp toggleListening]; };
  self.composer.onSuggestion = ^(NSString *mode) { [weakApp switchMode:mode]; };

  self.repoPill = [self menuPill:@"folder" action:@selector(openRepoMenu) maxWidth:128];
  self.agentsPill = [self menuPill:@"globe" action:@selector(openAgentsMenu) maxWidth:128];

  self.fixPill = [PillButton pill:@"Fix" symbol:nil target:self action:@selector(pickFix)];
  self.talkPill = [PillButton pill:@"Talk" symbol:nil target:self action:@selector(pickTalk)];
  self.watchPill = [PillButton pill:@"Watch" symbol:nil target:self action:@selector(pickWatch)];
  for (PillButton *p in @[ self.fixPill, self.talkPill, self.watchPill ]) {
    p.radio = YES;
    p.height = kRail - 4;
    p.padX = 8;
  }
  self.fixPill.accessibilityLabel = @"Fix mode";
  self.fixPill.toolTip = @"Fix: each agent fixes it on its own branch";
  self.talkPill.accessibilityLabel = @"Talk mode";
  self.talkPill.toolTip = @"Talk: ask the agents, they answer out loud";
  self.watchPill.accessibilityLabel = @"Watch mode";
  self.watchPill.toolTip = @"Watch: follow your own Claude Code, Codex and Gemini sessions, with stats and goals";
  NSStackView *modeSeg = [NSStackView stackViewWithViews:@[ self.fixPill, self.talkPill, self.watchPill ]];
  modeSeg.spacing = 0;
  modeSeg.edgeInsets = NSEdgeInsetsMake(2, 2, 2, 2);
  modeSeg.wantsLayer = YES;
  modeSeg.layer.cornerRadius = kRail / 2;
  modeSeg.layer.borderWidth = 1;
  modeSeg.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.12].CGColor;
  modeSeg.layer.backgroundColor = [NSColor colorWithWhite:1 alpha:0.05].CGColor;
  modeSeg.accessibilityElement = YES;
  modeSeg.accessibilityRole = NSAccessibilityRadioGroupRole;
  modeSeg.accessibilityLabel = @"Mode";

  self.screenToggle = [self iconToggle:@"display" label:@"Show my screen" tip:@"Show my screen: send a screenshot with the request"
                                action:@selector(toggleScreen)];
  self.speakToggle = [self iconToggle:@"speaker.wave.2" label:@"Speak replies" tip:@"Speak replies out loud"
                               action:@selector(toggleSpeak)];
  [self.composer setLeading:@[ self.repoPill, self.agentsPill ]
                   trailing:@[ modeSeg, self.screenToggle, self.speakToggle ]];
  // Start in the mode you used last (or `--watch` / `--talk` / `--fix` at launch).
  NSString *start = self.snapshotting ? @"fix" : ([NSUserDefaults.standardUserDefaults stringForKey:@"mode"] ?: @"fix");
  NSArray *args = NSProcessInfo.processInfo.arguments;
  for (NSString *arg in args)
    if ([@[ @"--fix", @"--talk", @"--watch" ] containsObject:arg]) start = [arg substringFromIndex:2];
  [self switchMode:start];
  // `--say "@Codex …"`: start a conversation at launch, as if typed in Watch (for scripts and tests).
  NSUInteger say = [args indexOfObject:@"--say"];
  if (say != NSNotFound && say + 1 < args.count && !self.snapshotting) {
    NSString *text = args[say + 1];
    [self switchMode:@"watch"];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{ [self watchSubmit:text]; });
  }

  self.status = Label(@"", 11, NSFontWeightRegular, 0.8);
  self.status.hidden = YES;

  // Results
  self.results = [[NSStackView alloc] init];
  self.results.orientation = NSUserInterfaceLayoutOrientationVertical;
  self.results.alignment = NSLayoutAttributeLeading;
  self.results.spacing = kGap;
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

  // Trace timeline: hidden until Codex, Claude and Gemini are all running on one fix (or, in
  // Watch, while any watched agent is active). The timeline fills the card's width and draws
  // its own 16pt inset; the detail line below is inset 16 too.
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
  self.traceDetail.selectable = NO;
  self.traceDetail.font = [NSFont monospacedSystemFontOfSize:10 weight:NSFontWeightRegular];
  self.traceView.onSelect = ^(NSDictionary *sp) { [weakApp showSpan:sp]; };
  self.traceCard = [NSStackView stackViewWithViews:@[ self.traceScroll, self.traceDetail ]];
  self.traceCard.orientation = NSUserInterfaceLayoutOrientationVertical;
  self.traceCard.alignment = NSLayoutAttributeCenterX;
  self.traceCard.spacing = kGap;
  self.traceCard.edgeInsets = NSEdgeInsetsMake(0, 0, kInset - 4, 0);
  StyleCard(self.traceCard);
  [self.traceScroll.widthAnchor constraintEqualToAnchor:self.traceCard.widthAnchor constant:-2].active = YES;
  [self.traceDetail.widthAnchor constraintEqualToAnchor:self.traceCard.widthAnchor constant:-2 * kInset].active = YES;
  self.traceCard.hidden = YES;

  // Top to bottom: header, results (they take the free height), trace, status, then the
  // suggestions and the composer docked at the bottom. 16pt margins, 8pt gaps.
  NSStackView *main = [NSStackView stackViewWithViews:@[ header, self.scroll, self.traceCard, self.status, self.composer ]];
  main.orientation = NSUserInterfaceLayoutOrientationVertical;
  main.alignment = NSLayoutAttributeLeading;
  main.spacing = kGap;
  main.detachesHiddenViews = YES;
  main.edgeInsets = NSEdgeInsetsMake(kMargin, kMargin, kMargin, kMargin);
  main.translatesAutoresizingMaskIntoConstraints = NO;
  [main setCustomSpacing:2 * kGap afterView:header];
  [bg addSubview:main];
  [NSLayoutConstraint activateConstraints:@[
    [main.leadingAnchor constraintEqualToAnchor:bg.leadingAnchor],
    [main.trailingAnchor constraintEqualToAnchor:bg.trailingAnchor],
    [main.topAnchor constraintEqualToAnchor:bg.topAnchor],
    [main.bottomAnchor constraintEqualToAnchor:bg.bottomAnchor],
    [header.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-2 * kMargin],
    [self.composer.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-2 * kMargin],
    [self.traceCard.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-2 * kMargin],
    [self.scroll.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-2 * kMargin],
    [self.status.widthAnchor constraintEqualToAnchor:main.widthAnchor constant:-2 * kMargin],
  ]];
  [self.scroll setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationVertical];
  [self.scroll setContentCompressionResistancePriority:1 forOrientation:NSLayoutConstraintOrientationVertical];
}

#pragma mark Brief box

// Click: the small brief box. Right-click or ⌥-click: a menu with the full panel.
- (void)statusClick {
  NSEvent *e = NSApp.currentEvent;
  if (e.type == NSEventTypeRightMouseUp || (e.modifierFlags & NSEventModifierFlagOption)) {
    NSMenu *m = [[NSMenu alloc] initWithTitle:@"Halo"];
    NSMenuItem *run = [m addItemWithTitle:@"Run the rules on the open file" action:@selector(sendBrief) keyEquivalent:@""];
    run.target = self;
    NSMenuItem *full = [m addItemWithTitle:@"Open full panel" action:@selector(togglePanel) keyEquivalent:@""];
    full.target = self;
    NSMenuItem *repo = [m addItemWithTitle:[NSString stringWithFormat:@"Repo: %@", [[self repoPath] lastPathComponent] ?: @"none"] action:@selector(chooseRepo) keyEquivalent:@""];
    repo.target = self;
    [m addItem:NSMenuItem.separatorItem];
    [m addItemWithTitle:@"Quit Halo" action:@selector(terminate:) keyEquivalent:@"q"];
    self.item.menu = m;  // shown once for this click, then the click goes back to the brief box
    [self.item.button performClick:nil];
    self.item.menu = nil;
    return;
  }
  [self toggleBrief];
}

- (void)buildBrief {
  NSPanel *p = [[FXPanel alloc] initWithContentRect:NSMakeRect(0, 0, 520, 74)
                                          styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                                            backing:NSBackingStoreBuffered
                                              defer:YES];
  p.opaque = NO;
  p.backgroundColor = NSColor.clearColor;
  p.hasShadow = YES;
  p.level = NSStatusWindowLevel;
  p.hidesOnDeactivate = NO;
  p.releasedWhenClosed = NO;
  p.becomesKeyOnlyIfNeeded = NO;
  p.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
  NSVisualEffectView *bg = [[NSVisualEffectView alloc] initWithFrame:p.contentView.bounds];
  bg.material = NSVisualEffectMaterialHUDWindow;
  bg.state = NSVisualEffectStateActive;
  bg.blendingMode = NSVisualEffectBlendingModeBehindWindow;
  bg.wantsLayer = YES;
  bg.layer.cornerRadius = 16;
  bg.layer.masksToBounds = YES;
  bg.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  p.contentView = bg;
  NSTextField *f = [[NSTextField alloc] initWithFrame:NSMakeRect(16, 34, 488, 28)];
  f.placeholderString = @"Return runs the rules: fix security issues and bugs in your open file. Or type a brief.";
  f.font = [NSFont systemFontOfSize:15 weight:NSFontWeightMedium];
  f.bezeled = NO;
  f.drawsBackground = NO;
  f.focusRingType = NSFocusRingTypeNone;
  f.target = self;
  f.action = @selector(sendBrief);
  [bg addSubview:f];
  NSTextField *st = [NSTextField labelWithString:@""];
  st.frame = NSMakeRect(16, 10, 488, 18);
  st.font = [NSFont systemFontOfSize:11 weight:NSFontWeightRegular];
  st.textColor = NSColor.secondaryLabelColor;
  st.lineBreakMode = NSLineBreakByTruncatingTail;
  [bg addSubview:st];
  self.brief = p;
  self.briefField = f;
  self.briefStatus = st;
}

- (void)toggleBrief {
  if (!self.brief) [self buildBrief];
  if (self.brief.isVisible) { [self.brief orderOut:nil]; return; }
  NSRunningApplication *fa = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (fa.processIdentifier != getpid()) self.lastEditorApp = fa;
  // Under the menu bar icon; top centre of the main screen when the icon isn't placed yet.
  NSWindow *bw = self.item.button.window;
  NSRect s = (bw.screen ?: NSScreen.mainScreen).visibleFrame;
  NSRect b = bw ? [bw convertRectToScreen:self.item.button.frame] : NSZeroRect;
  CGFloat x = NSIsEmptyRect(b) ? NSMidX(s) - 260 : MIN(MAX(NSMidX(b) - 260, NSMinX(s) + 8), NSMaxX(s) - 528);
  [self.brief setFrameOrigin:NSMakePoint(x, NSMaxY(s) - 74 - 6)];
  [self updateBriefStatus];
  [NSApp activateIgnoringOtherApps:YES];
  [self.brief makeKeyAndOrderFront:nil];
  [self.brief makeFirstResponder:self.briefField];
}

- (void)sendBrief {
  NSString *text = [self.briefField.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if (!text.length) text = [self rulesBrief];  // nothing typed: the built-in rules
  if (![self repoPath]) { self.briefStatus.stringValue = @"Pick a repo first: right-click the Halo icon > Repo."; return; }
  NSDictionary *req = @{@"mode" : @"fix", @"text" : text, @"agents" : @[ @"codex", @"claude", @"gemini" ], @"brief" : @YES, @"screen" : @YES, @"scope" : @"workspace"};
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  self.briefStatus.stringValue = @"Sending…";
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    NSDictionary *r = Core(fx_submit(json.UTF8String));
    dispatch_async(dispatch_get_main_queue(), ^{
      if ([r[@"ok"] boolValue]) {
        self.briefJob = r[@"id"];
        self.briefField.stringValue = @"";
        [self.brief orderOut:nil];  // out of the way: watch the editor
      } else {
        self.briefStatus.stringValue = [r[@"error"] isKindOfClass:NSString.class] ? r[@"error"] : @"Couldn't send.";
      }
    });
  });
}

// The rules the three cursors follow when nothing is typed, kept in ~/.halo/rules.md so they
// can be changed without a rebuild.
- (NSString *)rulesBrief {
  NSString *path = [NSHomeDirectory() stringByAppendingPathComponent:@".halo/rules.md"];
  NSString *rules = [NSString stringWithContentsOfFile:path encoding:NSUTF8StringEncoding error:nil];
  if (!rules.length) {
    rules = @"Rules for the three cursors:\n"
             "1. Work on the file open in the editor (named below). If it can't be found, use the most recently changed source file in the repo.\n"
             "2. Scan it for security issues first (injection, unsafe eval or exec, hard-coded secrets, missing input checks, unsafe file or network use), then for real bugs.\n"
             "3. Fix each issue with the smallest change that fixes it. Don't reformat, rename or refactor anything else.\n"
             "4. Edit the file directly. Don't commit, don't add new files, don't change tests unless a fix needs it.\n"
             "5. Your version will be compared with two other agents' versions, and the one most of you agree on wins, so fix what clearly needs fixing and skip matters of taste.\n";
    [rules writeToFile:path atomically:YES encoding:NSUTF8StringEncoding error:nil];
  }
  NSString *front = @"";
  NSRunningApplication *fa = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (fa.processIdentifier == getpid()) fa = self.lastEditorApp;
  CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
  for (NSDictionary *w in (__bridge NSArray *)list)
    if ([w[(id)kCGWindowOwnerPID] intValue] == fa.processIdentifier && [w[(id)kCGWindowLayer] intValue] == 0 && [w[(id)kCGWindowName] length]) {
      front = w[(id)kCGWindowName];
      break;
    }
  if (list) CFRelease(list);
  return [NSString stringWithFormat:@"%@\nEditor window in front: \"%@\" (%@).", rules, front, fa.localizedName ?: @"unknown editor"];
}

// One line on the brief's job: each agent's state, then what was written.
- (void)updateBriefStatus {
  if (!self.briefStatus) return;
  NSString *repo = [[self repoPath] lastPathComponent];
  NSDictionary *job = nil;
  for (NSDictionary *j in self.snap[@"jobs"]) if ([j[@"id"] isEqual:self.briefJob]) job = j;
  if (!job) { self.briefStatus.stringValue = repo ? [NSString stringWithFormat:@"Writes into %@. Right-click the icon for more.", repo] : @"Right-click the icon to pick a repo."; return; }
  NSMutableArray *parts = [NSMutableArray array];
  for (NSDictionary *r in job[@"runs"]) [parts addObject:[NSString stringWithFormat:@"%@ %@", r[@"label"], r[@"state"]]];
  NSString *line = [parts componentsJoinedByString:@" · "];
  if ([job[@"consensus"] isKindOfClass:NSString.class]) line = [line stringByAppendingFormat:@"  —  %@", job[@"consensus"]];
  self.briefStatus.stringValue = line;
  self.briefStatus.toolTip = line;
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
  [self.composer focus];
}

- (void)hidePanel { [self.panel orderOut:nil]; }

#pragma mark Rail settings

- (NSString *)repoPath { return [self.snap[@"repo"] isKindOfClass:NSString.class] ? self.snap[@"repo"] : nil; }
- (NSString *)repoBranch { return [self.snap[@"branch"] isKindOfClass:NSString.class] ? self.snap[@"branch"] : nil; }

// Watch: the ticked agents, signed in or not (their logs are read either way).
- (NSArray<NSString *> *)watchedAgents {
  NSMutableArray *a = [NSMutableArray array];
  for (int i = 0; i < 3; i++)
    if ([self.agentsOn containsObject:kAgents[i]]) [a addObject:kAgents[i]];
  return a;
}

// Agents that are ticked and signed in: the ones a request goes to.
- (NSArray<NSString *> *)activeAgents {
  NSMutableArray *a = [NSMutableArray array];
  for (int i = 0; i < 3; i++)
    if ([self.agentsOn containsObject:kAgents[i]] && [self.snap[@"sign_in"][kAgents[i]] isEqual:@"ready"]) [a addObject:kAgents[i]];
  return a;
}

- (void)updateRail {
  NSString *repo = [self repoPath], *branch = [self repoBranch];
  NSString *repoText = repo ? repo.lastPathComponent : @"Choose repo";
  self.repoPill.attributedTitle = PillTitle(repoText, YES);
  self.repoPill.accessibilityLabel = repo ? [NSString stringWithFormat:@"Repo: %@, branch %@", repo.lastPathComponent, branch ?: @"unknown"] : @"Choose repo";
  self.repoPill.toolTip = repo ? [NSString stringWithFormat:@"%@ (%@)", [repo stringByAbbreviatingWithTildeInPath], branch ?: @"?"] : @"Pick the git repo the agents work on";
  [self.repoPill invalidateIntrinsicContentSize];

  if ([self.mode isEqual:@"watch"]) {
    NSArray *on = [self watchedAgents];
    NSString *who = on.count == 3 ? @"All agents" : on.count == 1 ? AgentLabel(on[0]) : [NSString stringWithFormat:@"%lu agents", (unsigned long)on.count];
    self.agentsPill.attributedTitle = PillTitle(who, YES);
    self.agentsPill.image = Symbol(@"eye", 12, NSFontWeightMedium, nil);
    self.agentsPill.contentTintColor = NSColor.secondaryLabelColor;
    NSMutableArray *names = [NSMutableArray array];
    for (NSString *a in on) [names addObject:AgentLabel(a)];
    NSString *desc = [NSString stringWithFormat:@"Goals go to: %@", names.count ? [names componentsJoinedByString:@", "] : @"no agent"];
    self.agentsPill.accessibilityLabel = desc;
    self.agentsPill.toolTip = desc;
    [self.agentsPill invalidateIntrinsicContentSize];
    return;
  }
  NSArray *active = [self activeAgents];
  NSString *who = active.count == 1 ? AgentLabel(active[0]) : [NSString stringWithFormat:@"%lu agents", (unsigned long)active.count];
  NSInteger si = ScopeIndex(self.composer.scope);
  self.agentsPill.attributedTitle = PillTitle(self.composer.deep ? [who stringByAppendingString:@" · Deep"] : who, YES);
  self.agentsPill.image = Symbol(kScopeIcons[si], 12, NSFontWeightMedium, nil);
  self.agentsPill.contentTintColor = self.composer.deep ? NSColor.controlAccentColor : NSColor.secondaryLabelColor;
  NSMutableArray *names = [NSMutableArray array];
  for (NSString *a in active) [names addObject:AgentLabel(a)];
  NSString *desc = [NSString stringWithFormat:@"Agents: %@. Scope: %@. Deep search %@.", names.count ? [names componentsJoinedByString:@", "] : @"none",
                                              kScopeLabels[si], self.composer.deep ? @"on" : @"off"];
  self.agentsPill.accessibilityLabel = desc;
  self.agentsPill.toolTip = desc;
  [self.agentsPill invalidateIntrinsicContentSize];
}

// The composer sits at the bottom of the panel, so its menus open upwards, over the panel.
- (void)popUp:(NSMenu *)m under:(NSView *)v {
  [m update];
  CGFloat y = v.isFlipped ? -(m.size.height + 4) : v.bounds.size.height + m.size.height + 4;
  [m popUpMenuPositioningItem:nil atLocation:NSMakePoint(0, y) inView:v];
}

- (void)openRepoMenu {
  NSString *repo = [self repoPath];
  if (!repo) { [self chooseRepo]; return; }
  NSMenu *m = [[NSMenu alloc] initWithTitle:@"Repo"];
  NSMenuItem *path = [[NSMenuItem alloc] initWithTitle:[repo stringByAbbreviatingWithTildeInPath] action:nil keyEquivalent:@""];
  path.image = Symbol(@"folder", 13, NSFontWeightRegular, nil);
  path.enabled = NO;
  [m addItem:path];
  NSMenuItem *br = [[NSMenuItem alloc] initWithTitle:[NSString stringWithFormat:@"Branch: %@", [self repoBranch] ?: @"?"] action:nil keyEquivalent:@""];
  br.image = Symbol(@"arrow.triangle.branch", 13, NSFontWeightRegular, nil);
  br.enabled = NO;
  [m addItem:br];
  [m addItem:NSMenuItem.separatorItem];
  NSMenuItem *only = [[NSMenuItem alloc] initWithTitle:@"Watch only this repo" action:@selector(toggleWatchRepoOnly) keyEquivalent:@""];
  only.target = self;
  only.toolTip = @"In Watch, follow only agent sessions working in this folder";
  only.state = self.watchRepoOnly ? NSControlStateValueOn : NSControlStateValueOff;
  [m addItem:only];
  NSMenuItem *ch = [[NSMenuItem alloc] initWithTitle:@"Change…" action:@selector(chooseRepo) keyEquivalent:@""];
  ch.target = self;
  [m addItem:ch];
  [self popUp:m under:self.repoPill];
}

// Agent cursors: once a second, ask the core which file each working agent is on and place
// its pointer over the editor window showing that file. Logs are read off the main thread.
- (void)pollCursors {
  if (self.snapshotting || self.cursorsBusy) return;
  if (![NSUserDefaults.standardUserDefaults boolForKey:@"agentCursors"]) { [self.cursors hideAll]; return; }
  self.cursorsBusy = YES;
  self.cursors.follow = [NSUserDefaults.standardUserDefaults boolForKey:@"agentsDriveEditor"];
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
    NSDictionary *r = Core(fx_cursors(0));
    dispatch_async(dispatch_get_main_queue(), ^{
      self.cursorsBusy = NO;
      NSArray *c = [r isKindOfClass:NSDictionary.class] ? r[@"cursors"] : nil;
      self.lastCursors = [c isKindOfClass:NSArray.class] ? c : @[];
      if ([NSUserDefaults.standardUserDefaults boolForKey:@"agentCursors"]) [self.cursors apply:self.lastCursors];
    });
  });
}

- (void)toggleDriveEditor {
  NSUserDefaults *d = NSUserDefaults.standardUserDefaults;
  [d setBool:![d boolForKey:@"agentsDriveEditor"] forKey:@"agentsDriveEditor"];
}

- (void)toggleCursors {
  NSUserDefaults *d = NSUserDefaults.standardUserDefaults;
  [d setBool:![d boolForKey:@"agentCursors"] forKey:@"agentCursors"];
  [self pollCursors];
}

- (void)toggleWatchRepoOnly {
  self.watchRepoOnly = !self.watchRepoOnly;
  self.watchSig = nil;
  [self pollWatch];
}

- (void)openAgentsMenu {
  NSMenu *m = [[NSMenu alloc] initWithTitle:@"Agents"];
  m.autoenablesItems = NO;
  if ([self.mode isEqual:@"watch"]) {
    // Watch: which agents a goal is for. Every agent's logs are read, signed in or not.
    [m addItem:[NSMenuItem sectionHeaderWithTitle:@"Goals go to"]];
    for (int i = 0; i < 3; i++) {
      NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:AgentLabel(kAgents[i]) action:@selector(toggleAgent:) keyEquivalent:@""];
      it.target = self;
      it.representedObject = kAgents[i];
      it.state = [self.agentsOn containsObject:kAgents[i]] ? NSControlStateValueOn : NSControlStateValueOff;
      [m addItem:it];
    }
    [self popUp:m under:self.agentsPill];
    return;
  }
  [m addItem:[NSMenuItem sectionHeaderWithTitle:@"Agents"]];
  NSDictionary *signIn = self.snap[@"sign_in"];
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i], *st = signIn[a];
    NSString *t = st == nil ? [AgentLabel(a) stringByAppendingString:@" (checking…)"]
                : [st isEqual:@"missing"] ? [AgentLabel(a) stringByAppendingString:@" (not installed)"]
                : [st isEqual:@"signin"]  ? [AgentLabel(a) stringByAppendingString:@" (signed out)"]
                                          : AgentLabel(a);
    NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:t action:@selector(toggleAgent:) keyEquivalent:@""];
    it.target = self;
    it.representedObject = a;
    it.enabled = [st isEqual:@"ready"];
    it.state = [self.agentsOn containsObject:a] && it.enabled ? NSControlStateValueOn : NSControlStateValueOff;
    [m addItem:it];
    if ([st isEqual:@"signin"]) {
      NSMenuItem *s = [[NSMenuItem alloc] initWithTitle:[NSString stringWithFormat:@"Sign in to %@…", AgentLabel(a)] action:@selector(signIn:) keyEquivalent:@""];
      s.target = self;
      s.representedObject = a;
      s.indentationLevel = 1;
      [m addItem:s];
    }
  }
  NSMenuItem *gm = [[NSMenuItem alloc] initWithTitle:@"Gemini model" action:nil keyEquivalent:@""];
  NSMenu *sub = [[NSMenu alloc] initWithTitle:@"Gemini model"];
  for (NSString *model in self.snap[@"gemini_models"]) {
    NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:model action:@selector(pickGeminiModel:) keyEquivalent:@""];
    it.target = self;
    it.state = [model isEqual:self.snap[@"gemini_model"]] ? NSControlStateValueOn : NSControlStateValueOff;
    [sub addItem:it];
  }
  gm.submenu = sub;
  [m addItem:gm];

  [m addItem:NSMenuItem.separatorItem];
  [m addItem:[NSMenuItem sectionHeaderWithTitle:@"Scope"]];
  NSInteger cur = ScopeIndex(self.composer.scope);
  for (int i = 0; i < 4; i++) {
    NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:kScopeLabels[i] action:@selector(pickScope:) keyEquivalent:@""];
    it.target = self;
    it.image = Symbol(kScopeIcons[i], 13, NSFontWeightRegular, kScopeLabels[i]);
    it.representedObject = kScopeIds[i];
    it.state = i == cur ? NSControlStateValueOn : NSControlStateValueOff;
    [m addItem:it];
  }
  [m addItem:NSMenuItem.separatorItem];
  NSMenuItem *curItem = [[NSMenuItem alloc] initWithTitle:@"Agent cursors in editors" action:@selector(toggleCursors) keyEquivalent:@""];
  curItem.target = self;
  curItem.toolTip = @"Show a colored pointer over your code editor where each agent is working: Codex white, Claude orange, Gemini multicolor";
  curItem.state = [NSUserDefaults.standardUserDefaults boolForKey:@"agentCursors"] ? NSControlStateValueOn : NSControlStateValueOff;
  [m addItem:curItem];
  NSMenuItem *driveItem = [[NSMenuItem alloc] initWithTitle:@"Agents drive the editor" action:@selector(toggleDriveEditor) keyEquivalent:@""];
  driveItem.target = self;
  driveItem.toolTip = @"When an agent's edit lands and your editor is in front, open that file at the changed line and put the agent's pointer on it. Waits until you've left mouse and keyboard alone for 3 seconds.";
  driveItem.state = [NSUserDefaults.standardUserDefaults boolForKey:@"agentsDriveEditor"] ? NSControlStateValueOn : NSControlStateValueOff;
  [m addItem:driveItem];
  NSMenuItem *deep = [[NSMenuItem alloc] initWithTitle:@"Deep search" action:@selector(toggleDeep) keyEquivalent:@""];
  deep.target = self;
  deep.toolTip = @"More review rounds and higher effort";
  deep.state = self.composer.deep ? NSControlStateValueOn : NSControlStateValueOff;
  [m addItem:deep];
  [self popUp:m under:self.agentsPill];
}

- (void)toggleAgent:(NSMenuItem *)it {
  NSString *a = it.representedObject;
  if ([self.agentsOn containsObject:a]) [self.agentsOn removeObject:a];
  else [self.agentsOn addObject:a];
  [self updateRail];
}

- (void)pickScope:(NSMenuItem *)it {
  self.composer.scope = it.representedObject;
  [self updateRail];
  [self.composer focus];
}

- (void)toggleDeep {
  self.composer.deep = !self.composer.deep;
  [self updateRail];
}

- (void)pickGeminiModel:(NSMenuItem *)it {
  fx_set_gemini_model(it.title.UTF8String);
  [self poll];
}

- (void)switchMode:(NSString *)mode {
  if (![@[ @"fix", @"talk", @"watch" ] containsObject:mode]) mode = @"fix";
  BOOL was = [self.mode isEqual:@"watch"], watch = [mode isEqual:@"watch"];
  self.mode = mode;
  if (!self.snapshotting) [NSUserDefaults.standardUserDefaults setObject:mode forKey:@"mode"];
  self.fixPill.on = [mode isEqual:@"fix"];
  self.talkPill.on = [mode isEqual:@"talk"];
  self.watchPill.on = watch;
  // Showing the screen and speaking replies are for Fix and Talk.
  self.screenToggle.hidden = watch;
  self.speakToggle.hidden = watch;
  ComposerTextView *tv = self.composer.textView;
  if (watch) {
    tv.placeholder = @"A goal to watch for, or @Codex, @Claude, @Gemini to talk";
    tv.accessibilityHelp = @"Set a goal for the agents you are watching, like \"don't touch package.json\". Return adds it, Shift-Return adds a line.";
    [self.composer setSuggestions:@[ @[ @"Don't touch package.json", @"watch" ], @[ @"Use pnpm, not npm", @"watch" ], @[ @"Keep the tests passing", @"watch" ] ]];
  } else {
    tv.placeholder = [mode isEqual:@"talk"] ? @"Ask the agents anything..." : @"Describe the bug to fix...";
    tv.accessibilityHelp = [mode isEqual:@"talk"] ? @"Ask the agents anything about your project. Return sends, Shift-Return adds a line."
                                                  : @"Describe the bug to fix. Return sends, Shift-Return adds a line.";
    [self.composer setSuggestions:@[ @[ @"Fix the bug on my screen", @"fix" ], @[ @"Explain this repo", @"talk" ], @[ @"Find flaky tests", @"talk" ] ]];
  }
  tv.needsDisplay = YES;
  if (!self.panel) return;
  [self updateRail];
  if (was != watch) {
    // The timeline shows the other mode's data now.
    self.traceCard.hidden = YES;
    self.traceView.trace = @{};
    self.watchSig = nil;
    self.suggestSig = nil;
    [self.suggestBox removeFromSuperview];
    [self render];
    if (watch) [self pollWatch];
  }
}

- (void)pickFix { [self switchMode:@"fix"]; }
- (void)pickTalk { [self switchMode:@"talk"]; }
- (void)pickWatch { [self switchMode:@"watch"]; }
- (void)toggleScreen { self.screenToggle.on = !self.screenToggle.on; }
- (void)toggleSpeak {
  self.speakToggle.on = !self.speakToggle.on;
  if (!self.speakToggle.on) [self.voice stopSpeakingAtBoundary:AVSpeechBoundaryWord];
}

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

- (void)signIn:(id)sender {
  NSString *agent = [sender isKindOfClass:NSMenuItem.class] ? [sender representedObject] : [sender identifier];
  char *c = fx_login_command(agent.UTF8String);
  NSString *cmd = [NSString stringWithUTF8String:c];
  fx_free(c);
  NSString *src = [NSString stringWithFormat:@"tell application \"Terminal\"\nactivate\ndo script \"%@\"\nend tell", cmd];
  NSDictionary *err = nil;
  [[[NSAppleScript alloc] initWithSource:src] executeAndReturnError:&err];
  [self setStatusText:err ? [NSString stringWithFormat:@"Run this in Terminal: %@", cmd]
                          : [NSString stringWithFormat:@"Finish %@'s sign-in in Terminal and your browser.", AgentLabel(agent)]];
}

- (void)setStatusText:(NSString *)s {
  self.status.stringValue = s ?: @"";
  self.status.hidden = !s.length;
}

- (void)send {
  if (self.listening) { [self stopListening:YES]; return; }
  if (self.composer.busy) return;
  // The composer's payload: { query, scope, deepSearch, attachments }.
  NSDictionary *payload = [self.composer payload];
  NSString *text = payload[@"query"];
  if (!text.length) return;
  if ([self.mode isEqual:@"watch"]) { [self watchSubmit:text]; return; }

  NSString *mode = self.mode;
  NSMutableArray *agents = [[self activeAgents] mutableCopy];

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

  BOOL screen = self.screenToggle.on;
  if (screen && !CGPreflightScreenCaptureAccess()) {
    // Asking makes macOS show its prompt (and, once allowed, offer to reopen Halo). Keep the
    // panel and the text where they are; nothing is sent yet.
    CGRequestScreenCaptureAccess();
    [self setStatusText:@"Halo needs Screen Recording to send your screen. Allow it in System Settings > Privacy & Security > Screen Recording; if macOS quits Halo, open it again and your panel comes back. Or turn off the screen button to send without it."];
    return;
  }
  NSDictionary *req = @{@"mode" : mode, @"text" : text, @"agents" : agents, @"screen" : @(screen),
                        @"scope" : payload[@"scope"], @"deep" : payload[@"deepSearch"], @"attachments" : payload[@"attachments"]};
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  self.composer.busy = YES;
  [self setStatusText:screen ? @"Looking at your screen through Freefall…" : @"Sending…"];
  if (screen) [self.panel orderOut:nil];

  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.35 * NSEC_PER_SEC)), dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    NSDictionary *r = Core(fx_submit(json.UTF8String));
    dispatch_async(dispatch_get_main_queue(), ^{
      self.composer.busy = NO;
      if (screen) [self showPanel];
      if ([r[@"ok"] boolValue]) {
        [self.composer clear];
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
        [self setStatusText:@"Allow Speech Recognition for Halo in System Settings > Privacy & Security."];
        return;
      }
      [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL ok) {
        dispatch_async(dispatch_get_main_queue(), ^{
          if (!ok) { [self setStatusText:@"Allow the microphone for Halo in System Settings > Privacy & Security."]; return; }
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
  self.composer.listening = YES;
  [self setStatusText:@"Listening… press ⌥Space or Return to send, the mic to stop."];
  self.composer.text = @"";
  self.task = [self.recognizer recognitionTaskWithRequest:req resultHandler:^(SFSpeechRecognitionResult *res, NSError *e) {
    if (res) dispatch_async(dispatch_get_main_queue(), ^{ self.composer.text = res.bestTranscription.formattedString; });
  }];
}

- (void)stopListening:(BOOL)thenSend {
  if (!self.listening) return;
  self.listening = NO;
  self.composer.listening = NO;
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
  if (!text.length || (!force && !self.speakToggle.on) || self.listening || self.snapshotting) return;
  AVSpeechUtterance *u = [AVSpeechUtterance speechUtteranceWithString:text];
  [self.voice speakUtterance:u];
}

#pragma mark Trace

- (void)pollTrace {
  if ([self.mode isEqual:@"watch"]) return;
  NSDictionary *t = Core(fx_trace());
  [self showTrace:t when:[t[@"all_three_started"] boolValue] && [t[@"spans"] count] > 0];
}

- (void)showTrace:(NSDictionary *)t when:(BOOL)show {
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
  self.traceHeight.constant = MIN(h, [self.mode isEqual:@"watch"] ? 264 : 320);
  self.traceView.needsDisplay = YES;
  if (newRun) [self.traceView scrollPoint:NSZeroPoint];  // header first
  NSDictionary *sel = [self.traceView selectedSpan];
  if (sel) [self showSpan:sel];
}

- (void)showSpan:(NSDictionary *)sp {
  if (!sp) {
    self.traceDetail.stringValue = [self.traceView watching] ? @"Click a step for its detail. = another agent did the same, ≠ only this agent did."
                                                             : @"Click a span for its detail.";
    return;
  }
  BOOL open = ![sp[@"end_ms"] isKindOfClass:NSNumber.class];
  double st = [sp[@"start_ms"] doubleValue], en = open ? [self.traceView.trace[@"now_ms"] doubleValue] : [sp[@"end_ms"] doubleValue];
  NSString *detail = [sp[@"detail"] isKindOfClass:NSString.class] ? sp[@"detail"] : @"";
  self.traceDetail.stringValue = [NSString stringWithFormat:@"%@  ·  %@  ·  %@  ·  +%@ → %@  (%@)%@%@", sp[@"label"], sp[@"kind"],
                                                            open ? @"running" : sp[@"status"], Dur(st), open ? @"now" : Dur(en), Dur(en - st),
                                                            detail.length ? @"\n" : @"", detail];
}

#pragma mark Watch

static NSString *Count(id n) {
  double v = [n doubleValue];
  if (v >= 1e6) return [NSString stringWithFormat:@"%.1fM", v / 1e6];
  if (v >= 1e3) return [NSString stringWithFormat:@"%.1fk", v / 1e3];
  return [NSString stringWithFormat:@"%.0f", v];
}

static NSString *Ago(id secs) {
  long s = [secs longValue];
  if (s < 60) return @"<1m ago";
  if (s < 3600) return [NSString stringWithFormat:@"%ldm ago", s / 60];
  return [NSString stringWithFormat:@"%ldh ago", s / 3600];
}

static NSString *Names(NSArray *paths) {
  NSMutableArray *n = [NSMutableArray array];
  for (NSString *p in paths) [n addObject:p.lastPathComponent];
  return [n componentsJoinedByString:@", "];
}

// Read the agents' logs off the main thread, once a second while Watch is showing.
- (void)pollWatch {
  if (self.watchBusy || self.snapshotting) return;
  // Watch on screen: every second, with screen checks. Otherwise Auto-talk still follows the
  // logs every 5 seconds (no screen checks), so the agents keep talking while the panel is hidden.
  BOOL shown = [self.mode isEqual:@"watch"] && self.panel.isVisible;
  if (!shown) {
    if (!self.autoOn || CACurrentMediaTime() - self.lastQuietPoll < 5) return;
    self.lastQuietPoll = CACurrentMediaTime();
  }
  self.watchBusy = YES;
  NSString *repo = self.watchRepoOnly ? ([self repoPath] ?: @"") : @"";
  NSString *front = shown ? [self frontAppJSON] : nil;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
    // The core checks the screen only every few seconds, and only for an agent's window.
    if (front) fx_free(fx_watch_screen(front.UTF8String));
    NSDictionary *w = Core(fx_watch(repo.length ? repo.fileSystemRepresentation : ""));
    dispatch_async(dispatch_get_main_queue(), ^{
      self.watchBusy = NO;
      self.autoOn = [w[@"auto"][@"on"] boolValue];
      if ([self.mode isEqual:@"watch"]) [self applyWatch:w];
    });
  });
}

// The app in front (not Halo itself) and its front window's title, when macOS shares it.
- (NSString *)frontAppJSON {
  NSRunningApplication *app = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (!app || [app isEqual:NSRunningApplication.currentApplication]) return nil;
  NSString *title = @"";
  CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
  for (NSDictionary *win in (__bridge NSArray *)list) {
    if ([win[(id)kCGWindowOwnerPID] intValue] == app.processIdentifier && [win[(id)kCGWindowLayer] intValue] == 0) {
      title = [win[(id)kCGWindowName] isKindOfClass:NSString.class] ? win[(id)kCGWindowName] : @"";
      break;
    }
  }
  if (list) CFRelease(list);
  NSDictionary *d = @{@"bundle" : app.bundleIdentifier ?: @"", @"name" : app.localizedName ?: @"", @"title" : title,
                      @"screen_ok" : @(CGPreflightScreenCaptureAccess())};
  return [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:d options:0 error:nil] encoding:NSUTF8StringEncoding];
}

- (void)applyWatch:(NSDictionary *)w {
  if (![w isKindOfClass:NSDictionary.class]) return;
  self.watchSnap = w;
  [self renderWatch];
  BOOL active = NO;
  for (NSDictionary *a in w[@"agents"]) active |= [a[@"active"] boolValue];
  NSDictionary *t = w[@"trace"];
  [self showTrace:t when:active && [t[@"spans"] count] > 0];
}

// Watch's cards: goals (with Copy and Remove), then one stats row per agent. Rebuilt only when
// their text changes, so a click is never lost to a refresh.
- (void)renderWatch {
  NSDictionary *w = self.watchSnap;
  NSArray *goals = w[@"goals"] ?: @[], *agents = w[@"agents"] ?: @[];

  NSMutableArray *sig = [NSMutableArray array];
  NSMutableArray<NSArray *> *agentLines = [NSMutableArray array];
  for (NSDictionary *a in agents) {
    NSString *state = a[@"state"];
    NSString *stuck = [a[@"stuck"] isKindOfClass:NSString.class] ? a[@"stuck"] : nil;
    NSString *head = stuck ? [NSString stringWithFormat:@"%@ · stuck: %@", state, stuck] : state;
    // One line of numbers: tokens, cost (Claude's log has it), tests, errors, last activity.
    long tp = [a[@"tests_pass"] longValue], tf = [a[@"tests_fail"] longValue];
    NSMutableString *tok = [NSMutableString stringWithFormat:@"%@ in · %@ out", Count(a[@"tokens_in"]), Count(a[@"tokens_out"])];
    if ([a[@"cost_usd"] isKindOfClass:NSNumber.class]) [tok appendFormat:@" · $%.2f", [a[@"cost_usd"] doubleValue]];
    [tok appendString:tp + tf ? [NSString stringWithFormat:@" · tests %ld/%ld", tp, tp + tf] : @" · no tests"];
    [tok appendFormat:@" · %@ %@ · %@", a[@"errors"], [a[@"errors"] longValue] == 1 ? @"error" : @"errors", Ago(a[@"last_event_ago_s"])];
    long talks = [a[@"talks"] longValue];
    if (talks) [tok appendFormat:@" · %ld auto-talk%@", talks, talks == 1 ? @"" : @"s"];
    NSString *work = [NSString stringWithFormat:@"%@ in, %@ out, %@ cached tokens · %@ commands", a[@"tokens_in"], a[@"tokens_out"], a[@"tokens_cached"], a[@"commands"]];
    NSArray *shared = a[@"files_shared"], *only = a[@"files_only"];
    NSString *files = @"No files edited";
    if (shared.count || only.count) {
      NSMutableArray *parts = [NSMutableArray array];
      if (only.count) [parts addObject:[NSString stringWithFormat:@"Only this agent: %@", Names(only)]];
      if (shared.count) [parts addObject:[NSString stringWithFormat:@"Shared: %@", Names(shared)]];
      files = [parts componentsJoinedByString:@" · "];
    }
    long sent = [a[@"sent"] longValue], dismissed = [a[@"dismissed"] longValue];
    if (sent || dismissed) [tok appendFormat:@" · %ld sent · %ld dismissed", sent, dismissed];
    if ([a[@"agent"] isEqual:@"claude-app"]) {
      // No log: only what the screen showed.
      tok = [NSMutableString stringWithFormat:@"seen on screen only · %@", Ago(a[@"last_event_ago_s"])];
      if (sent || dismissed) [tok appendFormat:@" · %ld sent · %ld dismissed", sent, dismissed];
      files = @"No log to read: the desktop app keeps none";
    }
    NSString *model = [a[@"model"] isKindOfClass:NSString.class] ? a[@"model"] : @"";
    NSArray *lines = @[ a[@"agent"], head, tok, work, files, @(stuck != nil), model ];
    [agentLines addObject:lines];
    [sig addObject:lines];
  }
  [sig addObject:goals];
  NSString *screenNote = [w[@"screen"][@"note"] isKindOfClass:NSString.class] ? w[@"screen"][@"note"] : nil;
  [sig addObject:screenNote ?: @""];
  // The gate: Watch looks only while an agent's task is running.
  NSDictionary *gate = [w[@"gate"] isKindOfClass:NSDictionary.class] ? w[@"gate"] : @{};
  BOOL watching = [gate[@"watching"] boolValue];
  NSMutableArray *who = [NSMutableArray array];
  for (NSString *g in gate[@"agents"] ?: @[]) [who addObject:AgentLabel(g)];
  NSString *gateText = watching
      ? [NSString stringWithFormat:@"● Watching %@ · stops when the task is done or quiet for %@ min", [who componentsJoinedByString:@", "], gate[@"idle_mins"] ?: @3]
      : @"Paused · no agent task running. Watch starts again with the next task.";
  [sig addObject:gateText];
  [sig addObject:w[@"auto"] ?: @""];
  [self renderSuggestions:w[@"suggestions"] ?: @[]];
  [self renderConversations:w[@"conversations"] ?: @[]];
  NSString *signature = [sig description];
  if ([signature isEqual:self.watchSig]) return;
  self.watchSig = signature;

  for (NSView *v in [self.results.arrangedSubviews copy])
    if (v != self.suggestBox && v != self.convBox) [v removeFromSuperview];

  // Goals.
  NSMutableArray *gv = [NSMutableArray array];
  NSTextField *gTitle = Label(@"GOALS", 10, NSFontWeightSemibold, 0.55);
  gTitle.selectable = NO;
  [gv addObject:gTitle];
  if (!goals.count) {
    [gv addObject:Label(@"Type what to watch for below, like \"don't touch package.json\" or \"use pnpm\". I mark a goal on the timeline and flag any step that breaks it.", 12, NSFontWeightRegular, 0.8)];
  }
  for (NSDictionary *g in goals) {
    NSArray *to = g[@"agents"];
    NSMutableArray *names = [NSMutableArray array];
    for (NSString *a in to) [names addObject:AgentLabel(a)];
    NSArray *hits = g[@"violations"];
    BOOL checkable = [g[@"checkable"] boolValue];
    NSTextField *text = Label(g[@"text"], 13, NSFontWeightSemibold, 1);
    if (hits.count) text.textColor = Hex(0xFF8A80, 1);
    NSString *meta = [NSString stringWithFormat:@"For %@ · %@", names.count ? [names componentsJoinedByString:@", "] : @"all agents",
                                                hits.count ? [NSString stringWithFormat:@"broken %lu×", (unsigned long)hits.count]
                                                : checkable ? @"checking the logs" : @"not checkable from logs; shown on the timeline"];
    NSTextField *metaL = Line(meta, 11, NSFontWeightRegular, 0.6);
    PillButton *send = SmallPill(@"Send", @"paperplane", self, @selector(sendGoal:));
    send.tag = [g[@"id"] integerValue];
    send.toolTip = @"Type it into the agent's window through Freefall, then press Return";
    self.goalAgents[@(send.tag)] = @[ g[@"text"], to ?: @[] ];
    PillButton *copy = SmallPill(@"Copy", @"doc.on.doc", self, @selector(copyGoal:));
    copy.toolTip = @"Copy it to paste into the agent";
    copy.identifier = g[@"text"];
    PillButton *rm = SmallPill(nil, @"xmark", self, @selector(removeGoal:));
    rm.tag = [g[@"id"] integerValue];
    rm.accessibilityLabel = [NSString stringWithFormat:@"Remove goal: %@", g[@"text"]];
    rm.toolTip = @"Remove this goal";
    NSStackView *row = Row(@[ metaL, FlexSpace(), send, copy, rm ]);
    NSMutableArray *items = [NSMutableArray arrayWithObjects:text, row, nil];
    // One line per agent and step: "Codex broke it 3×: npm test (latest 2m ago)".
    NSMutableArray *keys = [NSMutableArray array];
    NSMutableDictionary *n = [NSMutableDictionary dictionary], *latest = [NSMutableDictionary dictionary];
    for (NSDictionary *h in hits) {
      NSString *k = [NSString stringWithFormat:@"%@\t%@", h[@"agent"], h[@"step"]];
      if (!n[k]) [keys addObject:k];
      n[k] = @([n[k] intValue] + 1);
      if (!latest[k] || [h[@"ago_s"] longValue] < [latest[k] longValue]) latest[k] = h[@"ago_s"];
    }
    for (NSString *k in keys) {
      NSArray *p = [k componentsSeparatedByString:@"\t"];
      int c = [n[k] intValue];
      NSString *t = [NSString stringWithFormat:@"%@ broke it%@: %@ (%@%@)", AgentLabel(p[0]), c > 1 ? [NSString stringWithFormat:@" %d×", c] : @"", p[1],
                                               c > 1 ? @"latest " : @"", Ago(latest[k])];
      NSTextField *hl = Label(t, 11, NSFontWeightRegular, 1);
      hl.textColor = Hex(0xFF8A80, 1);
      [items addObject:hl];
    }
    NSStackView *goal = [NSStackView stackViewWithViews:items];
    goal.orientation = NSUserInterfaceLayoutOrientationVertical;
    goal.alignment = NSLayoutAttributeLeading;
    goal.spacing = 4;
    for (NSView *v in items) [v.widthAnchor constraintEqualToAnchor:goal.widthAnchor].active = YES;
    [gv addObject:goal];
  }
  NSView *gCard = Card(gv, kGap);
  [self.results addArrangedSubview:gCard];
  [gCard.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;

  // Agents: a name column, then state, tokens, work and files, all on one left edge.
  NSMutableArray *av = [NSMutableArray array];
  NSTextField *aTitle = Label(self.watchRepoOnly && [self repoPath] ? [NSString stringWithFormat:@"AGENTS IN %@", [self repoPath].lastPathComponent.uppercaseString]
                                                                    : @"AGENTS · FROM THEIR SESSION LOGS, READ-ONLY", 10, NSFontWeightSemibold, 0.55);
  aTitle.selectable = NO;
  [av addObject:aTitle];
  NSTextField *gl = Line(gateText, 11, NSFontWeightSemibold, 1);
  gl.textColor = watching ? Hex(0x69F0AE, 1) : [NSColor colorWithWhite:1 alpha:0.6];
  [av addObject:gl];
  NSDictionary *auto_ = [w[@"auto"] isKindOfClass:NSDictionary.class] ? w[@"auto"] : @{};
  BOOL autoOn = [auto_[@"on"] boolValue];
  NSString *autoText = autoOn ? [NSString stringWithFormat:@"Auto-talk on · agents review and help each other · %@ of %@ this hour", auto_[@"this_hour"] ?: @0, auto_[@"cap"] ?: @10]
                              : ([auto_[@"paused"] boolValue] && [auto_[@"enabled"] boolValue] ? @"Auto-talk paused" : @"Auto-talk off");
  NSTextField *al = Line(autoText, 11, NSFontWeightMedium, autoOn ? 0.85 : 0.6);
  PillButton *ab = SmallPill(autoOn ? @"Pause" : @"Turn on", autoOn ? @"pause.fill" : @"arrow.left.arrow.right", self, @selector(toggleAutoTalk:));
  ab.tag = autoOn ? 0 : 1;
  ab.toolTip = autoOn ? @"Stop the agents talking to each other on their own" : @"Let the agents review and help each other on their own";
  [av addObject:Row(@[ al, FlexSpace(), ab ])];
  if ([auto_[@"note"] isKindOfClass:NSString.class]) [av addObject:Label(auto_[@"note"], 11, NSFontWeightRegular, 0.6)];
  if (screenNote && watching) {
    NSTextField *sn = Line(screenNote, 11, NSFontWeightRegular, 0.6);
    [av addObject:sn];
  }
  if (!agentLines.count)
    [av addObject:Label(@"No Claude Code, Codex or Gemini sessions in the last day. Start one in its terminal or app and it shows up here.", 12, NSFontWeightRegular, 0.8)];
  NSArray *order = @[ @"codex", @"claude", @"claude-app", @"gemini" ];
  [agentLines sortUsingComparator:^NSComparisonResult(NSArray *x, NSArray *y) {
    return [@([order indexOfObject:x[0]]) compare:@([order indexOfObject:y[0]])];
  }];
  NSFont *mono = [NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightRegular];
  for (NSArray *l in agentLines) {
    NSTextField *name = Line(AgentLabel(l[0]), 12, NSFontWeightSemibold, 1);
    name.textColor = AgentColor(l[0]);
    [name.widthAnchor constraintEqualToConstant:72].active = YES;
    NSTextField *state = Line(l[1], 12, NSFontWeightMedium, 0.95);
    if ([l[5] boolValue]) state.textColor = Hex(0xFF8A80, 1);
    NSTextField *tok = Line(l[2], 11, NSFontWeightRegular, 0.75);
    tok.font = mono;
    tok.toolTip = l[3];  // exact counts, cached tokens and commands
    NSTextField *files = Line(l[4], 11, NSFontWeightRegular, 0.6);
    NSArray *lines = @[ state, tok, files ];
    NSStackView *col = [NSStackView stackViewWithViews:lines];
    col.orientation = NSUserInterfaceLayoutOrientationVertical;
    col.alignment = NSLayoutAttributeLeading;
    col.spacing = 2;
    for (NSView *v in lines) [v.widthAnchor constraintEqualToAnchor:col.widthAnchor].active = YES;
    NSStackView *row = [NSStackView stackViewWithViews:@[ name, col ]];
    row.orientation = NSUserInterfaceLayoutOrientationHorizontal;
    row.alignment = NSLayoutAttributeFirstBaseline;
    row.spacing = kGap;
    row.distribution = NSStackViewDistributionFill;
    [col setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
    [av addObject:row];
  }
  NSView *aCard = Card(av, kGap + 4);
  for (NSView *v in av)
    if ([v isKindOfClass:NSStackView.class] || v.class == NSTextField.class) [v.widthAnchor constraintEqualToAnchor:aCard.widthAnchor constant:-2 * kInset].active = YES;
  [self.results addArrangedSubview:aCard];
  [aCard.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
}

// Suggestion cards, above the goals. Rebuilt only when a suggestion comes, goes or changes,
// so an edit in progress is never wiped; the person's edits are kept by id.
- (void)renderSuggestions:(NSArray *)list {
  if (!self.suggestBox) {
    self.suggestBox = [[NSStackView alloc] init];
    self.suggestBox.orientation = NSUserInterfaceLayoutOrientationVertical;
    self.suggestBox.alignment = NSLayoutAttributeLeading;
    self.suggestBox.spacing = kGap;
    self.suggestBox.detachesHiddenViews = YES;
  }
  if (self.suggestBox.superview != self.results) {
    [self.results insertArrangedSubview:self.suggestBox atIndex:0];
    [self.suggestBox.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
  }
  NSString *sig = [NSString stringWithFormat:@"%@%@", list, self.suggestNotes];
  if ([sig isEqual:self.suggestSig]) return;
  self.suggestSig = sig;
  for (NSView *v in [self.suggestBox.arrangedSubviews copy]) [v removeFromSuperview];
  self.suggestBox.hidden = list.count == 0;
  for (NSDictionary *sg in list) {
    NSNumber *sid = sg[@"id"];
    NSString *agent = sg[@"agent"], *state = sg[@"state"];
    NSMutableArray *v = [NSMutableArray array];
    NSTextField *title = Line([NSString stringWithFormat:@"%@ %@", AgentLabel(agent), sg[@"reason"]], 13, NSFontWeightSemibold, 1);
    title.textColor = AgentColor(agent);
    [v addObject:title];
    if ([state isEqual:@"thinking"]) {
      [v addObject:Label(@"Looking into it…", 12, NSFontWeightRegular, 0.7)];
    } else {
      NSTextField *diag = Label(sg[@"diagnosis"], 12, NSFontWeightRegular, [state isEqual:@"failed"] ? 0.7 : 0.9);
      [v addObject:diag];
    }
    if ([state isEqual:@"ready"]) {
      NSTextField *msg = [NSTextField textFieldWithString:self.edits[sid] ?: sg[@"message"]];
      msg.font = [NSFont systemFontOfSize:12];
      msg.usesSingleLineMode = NO;
      msg.cell.wraps = YES;
      msg.cell.scrollable = NO;
      msg.lineBreakMode = NSLineBreakByWordWrapping;
      msg.bezelStyle = NSTextFieldRoundedBezel;
      msg.tag = sid.integerValue;
      msg.delegate = self;
      msg.accessibilityLabel = @"Message to send";
      [msg.heightAnchor constraintEqualToConstant:48].active = YES;
      [v addObject:msg];
      PillButton *send = SmallPill(@"Send", @"paperplane.fill", self, @selector(sendSuggestion:));
      send.fill = NSColor.controlAccentColor;
      send.stroke = nil;
      send.contentTintColor = NSColor.whiteColor;
      send.tag = sid.integerValue;
      send.identifier = agent;
      send.toolTip = [NSString stringWithFormat:@"Type this into %@'s window through Freefall, then press Return", AgentLabel(agent)];
      PillButton *copy = SmallPill(@"Copy", @"doc.on.doc", self, @selector(copySuggestion:));
      copy.tag = sid.integerValue;
      copy.identifier = sg[@"message"];
      PillButton *dis = SmallPill(@"Dismiss", nil, self, @selector(dismissSuggestion:));
      dis.tag = sid.integerValue;
      NSString *note = self.suggestNotes[sid];
      NSStackView *row = Row(@[ send, copy, dis, FlexSpace() ]);
      [v addObject:row];
      NSTextField *hint = Label(note ?: @"Nothing is typed until you click Send.", 11, NSFontWeightRegular, note ? 1 : 0.55);
      if (note) {
        hint.textColor = Hex(0xFFD180, 1);
        [v addObject:hint];
      } else {
        hint.selectable = NO;
        [row insertArrangedSubview:Line(@"Nothing is typed until you click Send.", 11, NSFontWeightRegular, 0.55) atIndex:3];
      }
    } else {
      PillButton *dis = SmallPill(@"Dismiss", nil, self, @selector(dismissSuggestion:));
      dis.tag = sid.integerValue;
      [v addObject:dis];
    }
    NSView *card = Card(v, kGap);
    card.layer.borderColor = [AgentColor(agent) colorWithAlphaComponent:0.55].CGColor;
    for (NSView *x in v)
      if ([x isKindOfClass:NSStackView.class] || x.class == NSTextField.class) [x.widthAnchor constraintEqualToAnchor:card.widthAnchor constant:-2 * kInset].active = YES;
    [self.suggestBox addArrangedSubview:card];
    [card.widthAnchor constraintEqualToAnchor:self.suggestBox.widthAnchor].active = YES;
  }
}

- (void)controlTextDidChange:(NSNotification *)n {
  NSTextField *f = n.object;
  if (f.tag > 0) self.edits[@(f.tag)] = f.stringValue;
}

- (void)copyText:(NSString *)t {
  [NSPasteboard.generalPasteboard clearContents];
  [NSPasteboard.generalPasteboard setString:t forType:NSPasteboardTypeString];
}

// Send: the only path that types anywhere, and only from this click.
- (void)sendText:(NSString *)text agents:(NSArray *)agents suggestion:(NSNumber *)sid {
  NSMutableDictionary *req = [@{@"text" : text, @"agents" : agents} mutableCopy];
  if (sid) req[@"suggestion"] = sid;
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  [self setStatusText:@"Sending through Freefall…"];
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    NSDictionary *r = Core(fx_watch_send(json.UTF8String));
    dispatch_async(dispatch_get_main_queue(), ^{
      if ([r[@"ok"] boolValue]) {
        [self setStatusText:[NSString stringWithFormat:@"Typed it into %@ (%@).", AgentLabel(r[@"agent"]), r[@"app"]]];
        if (sid) [self.edits removeObjectForKey:sid];
      } else {
        if ([r[@"copy"] boolValue]) [self copyText:text];
        [self setStatusText:r[@"error"]];
        if (sid && [r[@"consent"] boolValue]) self.suggestNotes[sid] = @"Allow Halo to type in Freefall: open Freefall and turn on Drive. I copied the message for now.";
      }
      self.watchSig = nil;
      self.suggestSig = nil;
      [self pollWatch];
    });
  });
}

- (void)sendSuggestion:(NSButton *)b {
  NSNumber *sid = @(b.tag);
  NSString *text = self.edits[sid];
  if (!text) {
    for (NSDictionary *sg in self.watchSnap[@"suggestions"]) if ([sg[@"id"] isEqual:sid]) text = sg[@"message"];
  }
  if (text.length) [self sendText:text agents:@[ b.identifier ] suggestion:sid];
}

- (void)copySuggestion:(NSButton *)b {
  [self copyText:self.edits[@(b.tag)] ?: b.identifier];
  [self setStatusText:@"Copied. Paste it into the agent's prompt."];
}

- (void)dismissSuggestion:(NSButton *)b {
  fx_watch_dismiss((unsigned int)b.tag);
  [self.edits removeObjectForKey:@(b.tag)];
  self.watchSig = nil;
  [self pollWatch];
}

// Watch's composer: "@Codex …" or "Ask Claude to review Gemini's change" starts a conversation;
// anything else is a goal.
- (void)watchSubmit:(NSString *)text {
  NSString *repo = self.watchRepoOnly ? ([self repoPath] ?: @"") : @"";
  NSDictionary *req = @{@"text" : text, @"repo" : repo};
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  NSDictionary *r = Core(fx_converse_start(json.UTF8String));
  if ([r[@"ok"] boolValue]) {
    [self.composer clear];
    [self setStatusText:[NSString stringWithFormat:@"Talking with %@. I'll answer back until it's done, for up to 6 replies.", AgentLabel(r[@"agent"])]];
    self.convSig = nil;
    [self pollWatch];
  } else if (r[@"addressed"] && ![r[@"addressed"] boolValue]) {
    [self addGoal:text];
  } else {
    [self setStatusText:r[@"error"]];
  }
}

static NSString *ConvState(NSDictionary *c) {
  NSString *st = c[@"state"], *who = AgentLabel(c[@"agent"]);
  NSString *kind = c[@"kind"] ?: @"chat", *other = [c[@"relay_from"] isKindOfClass:NSString.class] ? c[@"relay_from"] : nil;
  if (![kind isEqual:@"chat"] && other) {
    // Automatic exchanges alternate: the next reply comes from whoever didn't answer last.
    NSString *last = nil;
    for (NSDictionary *t in c[@"turns"]) if (![t[@"who"] isEqual:@"halo"] && ![t[@"who"] isEqual:@"you"]) last = t[@"who"];
    NSString *next = last ? ([last isEqual:other] ? c[@"agent"] : other) : ([kind isEqual:@"reconcile"] ? c[@"agent"] : other);
    who = AgentLabel(next);
  }
  long n = [c[@"replies"] longValue], max = [c[@"max_turns"] longValue];
  NSString *turn = [NSString stringWithFormat:@"%ld of %ld replies", n, max];
  if ([st isEqual:@"sending"] || [st isEqual:@"waiting"]) return [NSString stringWithFormat:@"Waiting for %@ · %@", who, turn];
  if ([st isEqual:@"thinking"]) return [NSString stringWithFormat:@"Writing the next message · %@", turn];
  if ([st isEqual:@"done"]) return [NSString stringWithFormat:@"Done · %@", turn];
  if ([st isEqual:@"needs_you"]) return @"Needs you";
  if ([st isEqual:@"ready"]) return @"Waiting for you to start it";
  if ([st isEqual:@"stopped"]) return @"Stopped";
  return @"Couldn't continue";
}

- (void)renderConversations:(NSArray *)list {
  if (!self.convBox) {
    self.convBox = [[NSStackView alloc] init];
    self.convBox.orientation = NSUserInterfaceLayoutOrientationVertical;
    self.convBox.alignment = NSLayoutAttributeLeading;
    self.convBox.spacing = kGap;
    self.convBox.detachesHiddenViews = YES;
  }
  // Only in the results while there is a conversation (a hidden, empty stack there upset the
  // panel's width).
  if (!list.count) {
    [self.convBox removeFromSuperview];
    self.convSig = nil;
    return;
  }
  self.convBox.translatesAutoresizingMaskIntoConstraints = NO;
  if (self.convBox.superview != self.results || self.results.arrangedSubviews.firstObject != self.convBox) {
    [self.convBox removeFromSuperview];
    [self.results insertArrangedSubview:self.convBox atIndex:0];
    [self.convBox.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
  }
  NSString *sig = [list description];
  if ([sig isEqual:self.convSig]) return;
  self.convSig = sig;
  for (NSView *v in [self.convBox.arrangedSubviews copy]) [v removeFromSuperview];
  for (NSDictionary *c in list) {
    NSString *agent = c[@"agent"], *st = c[@"state"];
    BOOL running = [@[ @"sending", @"waiting", @"thinking" ] containsObject:st];
    NSMutableArray *v = [NSMutableArray array];
    BOOL autoKind = ![c[@"kind"] ?: @"chat" isEqual:@"chat"];
    NSString *head = autoKind ? [@"Auto-talk · " stringByAppendingString:c[@"goal"]]
                   : [c[@"relay_from"] isKindOfClass:NSString.class]
                         ? [NSString stringWithFormat:@"%@, about %@'s work", AgentLabel(agent), AgentLabel(c[@"relay_from"])]
                         : [NSString stringWithFormat:@"Talking with %@", AgentLabel(agent)];
    NSTextField *title = Line(head, 13, NSFontWeightSemibold, 1);
    title.textColor = AgentColor(agent);
    PillButton *btn = running ? SmallPill(@"Stop", @"stop.fill", self, @selector(stopConversation:))
                              : SmallPill(@"Close", @"xmark", self, @selector(closeConversation:));
    btn.tag = [c[@"id"] integerValue];
    btn.toolTip = running ? @"Stop after the agent's current turn" : @"Remove this conversation from the panel";
    if ([st isEqual:@"ready"]) {
      PillButton *go = SmallPill(@"Start", @"play.fill", self, @selector(runConversation:));
      go.fill = NSColor.controlAccentColor;
      go.stroke = nil;
      go.contentTintColor = NSColor.whiteColor;
      go.tag = btn.tag;
      go.toolTip = @"Run this exchange in the background";
      [v addObject:Row(@[ title, FlexSpace(), go, btn ])];
    } else {
      [v addObject:Row(@[ title, FlexSpace(), btn ])];
    }
    NSTextField *state = Line(ConvState(c), 11, NSFontWeightMedium, 0.65);
    if (running) state.textColor = Hex(0x69F0AE, 1);
    if ([st isEqual:@"needs_you"] || [st isEqual:@"failed"]) state.textColor = Hex(0xFFD180, 1);
    [v addObject:state];
    // A finished conversation shows its last two turns; a running one all of them.
    NSArray *turns = c[@"turns"];
    if (!running && turns.count > 2) {
      [v addObject:Line([NSString stringWithFormat:@"%lu earlier messages", (unsigned long)turns.count - 2], 11, NSFontWeightRegular, 0.5)];
      turns = [turns subarrayWithRange:NSMakeRange(turns.count - 2, 2)];
    }
    for (NSDictionary *t in turns) {
      NSString *who = t[@"who"];
      BOOL you = [who isEqual:@"you"], halo = [who isEqual:@"halo"];
      NSTextField *w = Line(you ? @"YOU" : halo ? (autoKind ? @"HALO" : @"HALO, FOR YOU") : AgentLabel(who).uppercaseString, 10, NSFontWeightSemibold, 0.55);
      if (!you && !halo) w.textColor = AgentColor(who);
      NSString *text = [t[@"shown"] isKindOfClass:NSString.class] ? t[@"shown"] : t[@"text"];
      if (text.length > 700) text = [[text substringToIndex:699] stringByAppendingString:@"…"];
      NSTextField *body = Label(text, 12, NSFontWeightRegular, you || halo ? 0.8 : 1);
      NSStackView *turn = [NSStackView stackViewWithViews:@[ w, body ]];
      turn.orientation = NSUserInterfaceLayoutOrientationVertical;
      turn.alignment = NSLayoutAttributeLeading;
      turn.spacing = 4;
      [body.widthAnchor constraintEqualToAnchor:turn.widthAnchor].active = YES;
      [v addObject:turn];
    }
    if ([c[@"note"] isKindOfClass:NSString.class]) {
      NSTextField *note = Label(c[@"note"], 11, NSFontWeightRegular, 0.75);
      [v addObject:note];
    }
    NSView *card = Card(v, kGap);
    card.layer.borderColor = [AgentColor(agent) colorWithAlphaComponent:0.55].CGColor;
    for (NSView *x in v)
      if ([x isKindOfClass:NSStackView.class] || x.class == NSTextField.class) [x.widthAnchor constraintEqualToAnchor:card.widthAnchor constant:-2 * kInset].active = YES;
    [self.convBox addArrangedSubview:card];
    [card.widthAnchor constraintEqualToAnchor:self.convBox.widthAnchor].active = YES;
  }
}

- (void)runConversation:(NSButton *)b {
  NSDictionary *r = Core(fx_converse_run((unsigned int)b.tag));
  if (![r[@"ok"] boolValue]) [self setStatusText:r[@"error"]];
  self.convSig = nil;
  [self pollWatch];
}

- (void)toggleAutoTalk:(NSButton *)b {
  fx_auto_set(b.tag == 1);
  [self setStatusText:b.tag == 1 ? @"Auto-talk is on. Agents review and help each other when a task ends or one gets stuck." : @"Auto-talk paused."];
  self.watchSig = nil;
  [self pollWatch];
}

- (void)stopConversation:(NSButton *)b {
  fx_converse_stop((unsigned int)b.tag);
  self.convSig = nil;
  [self pollWatch];
}

- (void)closeConversation:(NSButton *)b {
  fx_converse_close((unsigned int)b.tag);
  self.convSig = nil;
  [self pollWatch];
}

- (void)sendGoal:(NSButton *)b {
  NSArray *g = self.goalAgents[@(b.tag)];
  if (g) [self sendText:g[0] agents:g[1] suggestion:nil];
}

- (void)addGoal:(NSString *)text {
  NSArray *on = [self watchedAgents];
  NSDictionary *req = @{@"text" : text, @"agents" : on.count == 3 ? @[] : on};
  NSString *json = [[NSString alloc] initWithData:[NSJSONSerialization dataWithJSONObject:req options:0 error:nil] encoding:NSUTF8StringEncoding];
  NSDictionary *r = Core(fx_watch_goal(json.UTF8String));
  if ([r[@"ok"] boolValue]) {
    [self.composer clear];
    [self setStatusText:[r[@"checkable"] boolValue] ? @"Goal set. I'll flag any step that breaks it."
                                                    : @"Goal set. I can't check this one from the logs, so it's marked on the timeline. Use Copy message to send it to an agent."];
  } else {
    [self setStatusText:r[@"error"]];
  }
  self.watchSig = nil;
  [self pollWatch];
}

- (void)copyGoal:(NSButton *)b {
  [self copyText:b.identifier];
  [self setStatusText:@"Copied. Paste it into the agent's prompt."];
}

- (void)removeGoal:(NSButton *)b {
  fx_watch_remove_goal((unsigned int)b.tag);
  self.watchSig = nil;
  [self pollWatch];
}

#pragma mark Snapshot

// `Halo --snapshot DIR`: build the panel offscreen in each mode with made-up data and write
// PNGs, to check the layout. Starts nothing: no agents, Freefall, microphone or speech, and
// reads no agent logs (the Watch data is the core's fixture).
- (void)snapshotTo:(NSString *)dir {
  gApp = self;
  self.snapshotting = YES;
  self.spoken = [NSMutableSet set];
  self.edits = [NSMutableDictionary dictionary];
  self.suggestNotes = [NSMutableDictionary dictionary];
  self.goalAgents = [NSMutableDictionary dictionary];
  self.agentsOn = [NSMutableSet setWithObjects:@"claude", @"codex", @"gemini", nil];
  NSDictionary *ready = @{@"claude" : @"ready", @"codex" : @"ready", @"gemini" : @"ready"};
  NSDictionary *fixJob = @{
    @"id" : @"j1", @"mode" : @"fix", @"text" : @"The cart total ignores the discount code",
    @"runs" : @[
      @{@"agent" : @"codex", @"label" : @"Codex", @"state" : @"ready", @"detail" : @"applies the discount before tax", @"branch" : @"halo/j1-codex",
        @"stat" : @"2 files changed, 14 insertions(+), 3 deletions(-)", @"files" : @[ @"src/cart.ts", @"src/cart.test.ts" ],
        @"reviews" : @[ @{@"by" : @"claude", @"round" : @1, @"verdict" : @"approve", @"notes" : @"Fix is minimal and the new test covers it."} ]},
      @{@"agent" : @"claude", @"label" : @"Claude", @"state" : @"reviewing", @"detail" : @"", @"files" : @[]},
      @{@"agent" : @"gemini", @"label" : @"Gemini", @"state" : @"failed", @"detail" : @"", @"error" : @"Tests still fail after 3 rounds.", @"files" : @[]},
    ]};
  NSDictionary *talkJob = @{
    @"id" : @"j2", @"mode" : @"talk", @"text" : @"Where is the discount applied?",
    @"runs" : @[ @{@"agent" : @"claude", @"label" : @"Claude", @"state" : @"answered",
                   @"reply" : @"In src/cart.ts, in total(): it subtracts the discount after tax, which is why the number is off. price.ts only formats it."} ]};
  NSMutableDictionary *snap = [@{@"repo" : @"/work/shop", @"branch" : @"main", @"sign_in" : ready, @"gemini_models" : @[], @"jobs" : @[]} mutableCopy];
  self.snap = snap;
  [self buildPanel];
  self.speakToggle.on = NO;
  self.traceShown = YES;  // no resize animation
  if (!dir) {  // `--check-edit` wants only the built panel, in Fix mode
    [self switchMode:@"fix"];
    return;
  }

  NSArray *shots = @[
    @[ @"1-fix-empty", @"fix", @720 ], @[ @"2-fix-results", @"fix", @720 ], @[ @"3-talk", @"talk", @720 ],
    @[ @"4-watch", @"watch", @900 ], @[ @"5-watch-typed", @"watch", @900 ], @[ @"6-watch-scrolled", @"watch", @900 ],
  ];
  for (NSArray *shot in shots) {
    NSString *name = shot[0];
    snap[@"jobs"] = [name hasPrefix:@"2"] ? @[ fixJob ] : [name hasPrefix:@"3"] ? @[ talkJob ] : @[];
    self.watchSig = nil;
    self.suggestSig = nil;
    if ([name hasSuffix:@"typed"]) self.suggestNotes[@1] = @"Allow Halo to type in Freefall: open Freefall and turn on Drive. I copied the message for now.";
    [self switchMode:shot[1]];
    [self.panel setFrame:NSMakeRect(0, 0, 576, [shot[2] doubleValue]) display:NO];
    if ([shot[1] isEqual:@"watch"]) {
      self.watchSnap = Core(fx_watch_fixture());
      [self applyWatch:self.watchSnap];
      self.traceView.selected = @"codex-4";
      [self showSpan:[self.traceView selectedSpan]];
    } else {
      [self render];
    }
    self.composer.text = [name hasSuffix:@"typed"] ? @"Don't touch package.json, and use pnpm" : @"";
    NSView *v = self.panel.contentView;
    [v layoutSubtreeIfNeeded];
    if (!self.traceCard.hidden) {
      [self.traceView setFrameSize:NSMakeSize(self.traceScroll.contentSize.width, self.traceView.contentHeight)];
      [v layoutSubtreeIfNeeded];
    }
    if ([name hasSuffix:@"scrolled"]) {
      // The stats card and the lower lanes (Claude app, Gemini).
      NSView *doc = self.scroll.documentView;
      [doc scrollPoint:NSMakePoint(0, NSMaxY(doc.bounds))];
      [self.traceView scrollPoint:NSMakePoint(0, NSMaxY(self.traceView.bounds))];
    }
    [v displayIfNeeded];
    NSBitmapImageRep *rep = [v bitmapImageRepForCachingDisplayInRect:v.bounds];
    [v cacheDisplayInRect:v.bounds toBitmapImageRep:rep];
    NSData *png = [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
    NSString *path = [[dir stringByAppendingPathComponent:[@"halo-" stringByAppendingString:name]] stringByAppendingPathExtension:@"png"];
    [png writeToFile:path atomically:YES];
    printf("%s\n", path.UTF8String);
  }
}

#pragma mark Render

- (void)poll {
  NSDictionary *s = Core(fx_snapshot());
  if (!s) return;
  self.snap = s;
  if ([s[@"version"] longLongValue] == self.version) return;
  self.version = [s[@"version"] longLongValue];
  [self updateBriefStatus];
  [self render];
}

- (void)render {
  if ([self.mode isEqual:@"watch"]) { [self updateRail]; [self renderWatch]; return; }
  NSDictionary *s = self.snap;
  NSString *repo = [s[@"repo"] isKindOfClass:NSString.class] ? s[@"repo"] : nil;
  NSString *branch = [s[@"branch"] isKindOfClass:NSString.class] ? s[@"branch"] : nil;
  (void)branch;
  [self updateRail];

  for (NSView *v in [self.results.arrangedSubviews copy]) [v removeFromSuperview];
  NSArray *jobs = s[@"jobs"];
  if (!jobs.count) {
    NSString *empty = repo ? @"See a bug? Press ⌥Space and say \"fix this\", then describe it. Each agent you ticked makes its own fix on its own branch, another agent reviews it, and you accept or discard it here.\n\nSwitch to Talk to just ask the agents a question. They answer out loud. Switch to Watch to follow the agents you run yourself."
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
    // What two or more agents agreed on, applied to your files (consensus.rs).
    if ([job[@"consensus"] isKindOfClass:NSString.class]) {
      NSTextField *agreed = Label([@"🤝  " stringByAppendingString:job[@"consensus"]], 11, NSFontWeightMedium, 0.9);
      agreed.maximumNumberOfLines = 4;
      [views addObject:agreed];
    }
    NSView *card = Card(views, kGap);
    [self.results addArrangedSubview:card];
    [card.widthAnchor constraintEqualToAnchor:self.results.widthAnchor].active = YES;
  }
  if (anyTalk) [self.results addArrangedSubview:SmallPill(@"Clear conversation", nil, self, @selector(clearTalk))];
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
    PillButton *acc = SmallPill(@"Accept (merge)", @"checkmark", self, @selector(acceptFix:));
    acc.fill = NSColor.controlAccentColor;
    acc.stroke = nil;
    acc.contentTintColor = NSColor.whiteColor;
    acc.identifier = key;
    PillButton *dis = SmallPill(@"Discard", nil, self, @selector(discardFix:));
    dis.identifier = key;
    NSTextField *br = Label(run[@"branch"], 10, NSFontWeightRegular, 0.5);
    [v addObject:Row(@[ acc, dis, br ])];
  } else if ([state isEqual:@"nochange"] || [state isEqual:@"failed"]) {
    if ([run[@"branch"] isKindOfClass:NSString.class]) {
      PillButton *dis = SmallPill(@"Clean up", nil, self, @selector(discardFix:));
      dis.identifier = key;
      [v addObject:dis];
    }
  }
  if ([state isEqual:@"answered"] && reply.length) {
    PillButton *say = SmallPill(@"Say it again", @"speaker.wave.2", self, @selector(speakRun:));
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
  s.spacing = 4;
  for (NSView *l in v)
    if ([l isKindOfClass:NSTextField.class]) [l.widthAnchor constraintEqualToAnchor:s.widthAnchor].active = YES;
  return s;
}

@end

// `--check-edit`: builds the real panel off screen and sends it ⌘A ⌘C ⌘X ⌘V ⌘Z ⇧⌘Z as AppKit
// key events, the way a key press arrives, then checks the composer's text. Puts the clipboard
// back afterwards. Prints one line per check and exits 1 if any fails.
static NSEvent *CmdKey(NSString *k, BOOL shift) {
  NSEventModifierFlags m = NSEventModifierFlagCommand | (shift ? NSEventModifierFlagShift : 0);
  return [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint modifierFlags:m timestamp:0
                      windowNumber:gApp.panel.windowNumber context:nil characters:k
       charactersIgnoringModifiers:k isARepeat:NO keyCode:0];
}

static int CheckEdit(App *app) {
  NSPasteboard *pb = NSPasteboard.generalPasteboard;
  NSString *saved = [pb stringForType:NSPasteboardTypeString];
  [app snapshotTo:nil];
  [app buildMainMenu];
  [app.panel setFrameOrigin:NSMakePoint(-4000, -4000)];
  [app.panel orderFrontRegardless];
  [app.panel makeKeyWindow];
  ComposerTextView *tv = app.composer.textView;
  [app.panel makeFirstResponder:tv];
  __block int failed = 0;
  void (^check)(NSString *, BOOL) = ^(NSString *what, BOOL ok) {
    printf("%s %s\n", ok ? "ok  " : "FAIL", what.UTF8String);
    if (!ok) failed++;
  };
  // Each shortcut goes the way a key press does: the Edit menu first, then the panel.
  BOOL (^press)(NSString *, BOOL) = ^BOOL(NSString *k, BOOL shift) {
    [app.panel makeKeyWindow];  // as when you click into the panel
    NSEvent *e = CmdKey(k, shift);
    BOOL handled = [NSApp.mainMenu performKeyEquivalent:e] || [app.panel performKeyEquivalent:e];
    // Let the run loop turn, as between real key presses: undo groups and the height animation finish.
    [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.3]];
    return handled;
  };
  BOOL (^panelOnly)(NSString *, BOOL) = ^BOOL(NSString *k, BOOL shift) {
    [app.panel makeKeyWindow];
    return [app.panel performKeyEquivalent:CmdKey(k, shift)];
  };

  check(@"panel can become key", app.panel.canBecomeKeyWindow);
  check(@"panel stays when Halo loses focus", !app.panel.hidesOnDeactivate);
  check(@"composer has focus", app.panel.firstResponder == tv);
  check(@"Edit menu has Undo Redo Cut Copy Paste Select All",
        [[[NSApp.mainMenu itemWithTitle:@""] submenu] isKindOfClass:NSMenu.class] || [NSApp.mainMenu numberOfItems] == 2);

  [tv insertText:@"halo check text" replacementRange:NSMakeRange(NSNotFound, 0)];
  [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.3]];
  check(@"typing goes into the composer", [tv.string isEqual:@"halo check text"]);
  check(@"⌘A selects all", press(@"a", NO) && tv.selectedRange.length == tv.string.length);
  check(@"⌘C copies", press(@"c", NO) && [[pb stringForType:NSPasteboardTypeString] isEqual:@"halo check text"]);
  check(@"⌘X cuts", press(@"x", NO) && tv.string.length == 0);
  check(@"⌘Z undoes the cut", press(@"z", NO) && [tv.string isEqual:@"halo check text"]);
  check(@"⇧⌘Z redoes it", press(@"z", YES) && tv.string.length == 0);
  CGFloat before = app.composer.textView.enclosingScrollView.frame.size.height;
  [pb clearContents];
  [pb setString:@"line one of a long prompt\nline two\nline three\nline four" forType:NSPasteboardTypeString];
  check(@"⌘V pastes multi-line text", press(@"v", NO) && [tv.string hasPrefix:@"line one"] && [tv.string hasSuffix:@"line four"]);
  [app.panel layoutIfNeeded];
  CGFloat after = app.composer.textView.enclosingScrollView.frame.size.height;
  check([NSString stringWithFormat:@"composer grows for pasted lines (%.0f to %.0fpt)", before, after], after > before);
  // Without the menu (another app active): the panel's own shortcuts.
  [tv setString:@""];
  check(@"⌘V works from the panel alone", panelOnly(@"v", NO) && [tv.string hasPrefix:@"line one"]);
  check(@"⌘A then ⌘X from the panel alone", panelOnly(@"a", NO) && panelOnly(@"x", NO) && tv.string.length == 0);
  check(@"right-click menu offers Paste", [[tv menuForEvent:[NSEvent mouseEventWithType:NSEventTypeRightMouseDown location:NSZeroPoint
      modifierFlags:0 timestamp:0 windowNumber:app.panel.windowNumber context:nil eventNumber:0 clickCount:1 pressure:1]]
      indexOfItemWithTarget:nil andAction:@selector(paste:)] >= 0);
  [tv setString:@""];
  [pb clearContents];
  if (saved) [pb setString:saved forType:NSPasteboardTypeString];
  printf("%s\n", failed ? "edit check FAILED" : "edit check passed");
  return failed ? 1 : 0;
}

int main(int argc, const char *argv[]) {
  @autoreleasepool {
    NSApplication *app = NSApplication.sharedApplication;
    app.activationPolicy = NSApplicationActivationPolicyAccessory;
    App *delegate = [[App alloc] init];
    if (argc == 3 && strcmp(argv[1], "--snapshot") == 0) {
      app.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
      [delegate snapshotTo:[NSString stringWithUTF8String:argv[2]]];
      return 0;
    }
    if (argc == 2 && strcmp(argv[1], "--check-edit") == 0) {
      gApp = delegate;
      return CheckEdit(delegate);
    }
    app.delegate = delegate;
    [app run];
  }
  return 0;
}
