// Headless display-list rasterizer. Foundation/CoreGraphics/CoreText only:
// no AppKit, windows, screen capture, HID, audio, network or vendor plugin.
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreText/CoreText.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>
#include <errno.h>
#include <stdlib.h>

static void invalid(NSString *reason) { @throw [NSException exceptionWithName:@"InvalidFrame" reason:reason userInfo:nil]; }
static double numeric(id value) {
    if (![value isKindOfClass:[NSNumber class]] || CFGetTypeID((__bridge CFTypeRef)value)==CFBooleanGetTypeID()) invalid(@"expected a finite number");
    double n=[value doubleValue]; if (!isfinite(n)) invalid(@"nonfinite number"); return n;
}
static double bounded(id value,double lo,double hi) { double n=numeric(value); if(n<lo || n>hi) invalid(@"number out of bounds"); return n; }
static void color(id value,CGFloat rgba[4]) {
    if(![value isKindOfClass:[NSArray class]] || ([value count]!=3 && [value count]!=4)) invalid(@"expected RGB or RGBA color");
    for(NSUInteger i=0;i<[value count];i++){double n=bounded(value[i],0,255);if(n!=floor(n))invalid(@"color must use bytes");rgba[i]=n/255.;}
    if([value count]==3)rgba[3]=1;
}
static CGRect rectangle(NSDictionary *op) {
    return CGRectMake(bounded(op[@"x"],-4096,4096),bounded(op[@"y"],-4096,4096),bounded(op[@"w"],0,4096),bounded(op[@"h"],0,4096));
}
static NSData *render(NSDictionary *request) {
    if(![request isKindOfClass:[NSDictionary class]])invalid(@"expected frame object");
    double w=bounded(request[@"width"],1,2048),h=bounded(request[@"height"],1,2048);
    if(w!=floor(w)||h!=floor(h)||(uint64_t)w*(uint64_t)h*4>4194304-8)invalid(@"frame exceeds shared-image bounds");
    id operations=request[@"ops"];if(![operations isKindOfClass:[NSArray class]] || [operations count]>1000)invalid(@"display-list operation limit");
    size_t width=(size_t)w,height=(size_t)h,length=width*height*4;
    NSMutableData *pixels=[NSMutableData dataWithLength:length];
    CGColorSpaceRef space=CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx=CGBitmapContextCreate(pixels.mutableBytes,width,height,8,width*4,space,kCGImageAlphaPremultipliedFirst|kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(space);if(!ctx)invalid(@"bitmap allocation failed");
    @try {
        CGContextSetRGBFillColor(ctx,0,0,0,1);CGContextFillRect(ctx,CGRectMake(0,0,width,height));
        CGContextTranslateCTM(ctx,0,height);CGContextScaleCTM(ctx,1,-1);
        for(id item in operations) {
            if(![item isKindOfClass:[NSDictionary class]])invalid(@"invalid operation");NSDictionary *op=item;
            CGFloat rgba[4];color(op[@"color"],rgba);
            CGContextSetRGBFillColor(ctx,rgba[0],rgba[1],rgba[2],rgba[3]);CGContextSetRGBStrokeColor(ctx,rgba[0],rgba[1],rgba[2],rgba[3]);
            NSString *kind=op[@"kind"];
            if([kind isEqual:@"rect"]) {CGContextFillRect(ctx,rectangle(op));}
            else if([kind isEqual:@"roundrect"]) {CGRect r=rectangle(op);CGFloat radius=bounded(op[@"radius"],0,64);CGPathRef path=CGPathCreateWithRoundedRect(r,radius,radius,NULL);CGContextAddPath(ctx,path);CGContextFillPath(ctx);CGPathRelease(path);}
            else if([kind isEqual:@"line"]) {CGContextSetLineWidth(ctx,bounded(op[@"thickness"],.1,32));CGContextMoveToPoint(ctx,bounded(op[@"x"],-4096,4096),bounded(op[@"y"],-4096,4096));CGContextAddLineToPoint(ctx,bounded(op[@"x2"],-4096,4096),bounded(op[@"y2"],-4096,4096));CGContextStrokePath(ctx);}
            else if([kind isEqual:@"text"]) {
                NSString *text=op[@"text"];if(![text isKindOfClass:[NSString class]] || text.length>256)invalid(@"text limit");
                CGFloat x=bounded(op[@"x"],-4096,4096),y=bounded(op[@"y"],-4096,4096),size=bounded(op[@"size"],8,36);
                CGFloat clipWidth=bounded(op[@"w"],1,4096);
                CTFontRef font=CTFontCreateWithName([op[@"mono"] isEqual:@YES]?CFSTR("Menlo"):CFSTR("HelveticaNeue"),size,NULL);
                CGColorRef ink=CGColorCreateGenericRGB(rgba[0],rgba[1],rgba[2],rgba[3]);
                NSDictionary *attrs=@{(__bridge NSString*)kCTFontAttributeName:(__bridge id)font,(__bridge NSString*)kCTForegroundColorAttributeName:(__bridge id)ink};
                NSAttributedString *string=[[NSAttributedString alloc] initWithString:text attributes:attrs];CTLineRef line=CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)string);
                CGContextSaveGState(ctx);CGContextClipToRect(ctx,CGRectMake(x,y-size-3,clipWidth,size*1.8));CGContextTranslateCTM(ctx,x,y);CGContextScaleCTM(ctx,1,-1);CGContextSetTextMatrix(ctx,CGAffineTransformIdentity);CGContextSetTextPosition(ctx,0,0);CTLineDraw(line,ctx);CGContextRestoreGState(ctx);
                CFRelease(line);CFRelease(font);CGColorRelease(ink);
            } else invalid(@"unknown drawing operation");
        }
    } @finally {CGContextRelease(ctx);}
    uint32_t dimensions[2]={CFSwapInt32HostToLittle((uint32_t)width),CFSwapInt32HostToLittle((uint32_t)height)};
    NSMutableData *frame=[NSMutableData dataWithBytes:dimensions length:8];[frame appendData:pixels];return frame;
}
static BOOL writeAll(const void *data,size_t length) {
    size_t at=0;while(at<length){ssize_t n=write(STDOUT_FILENO,(const char*)data+at,length-at);if(n<0 && errno==EINTR)continue;if(n<=0)return NO;at+=(size_t)n;}return YES;
}
int main(int argc,const char **argv) {
    (void)argv;if(argc!=1 || getenv("AC_LIVE_HID")){fprintf(stderr,"renderer expects only bounded stdin frames and no live-HID token\n");return 2;}
    @autoreleasepool {
        NSMutableData *pending=[NSMutableData data];uint8_t buffer[4096];
        for(;;){
            ssize_t n=read(STDIN_FILENO,buffer,sizeof buffer);if(n<0 && errno==EINTR)continue;if(n<0)return 2;if(n==0){if(pending.length){fprintf(stderr,"incomplete display list\n");return 2;}return 0;}
            [pending appendBytes:buffer length:(NSUInteger)n];
            for(;;){
                const uint8_t *newline=memchr(pending.bytes,'\n',pending.length);if(!newline){if(pending.length>1048576){fprintf(stderr,"display list exceeds 1MiB\n");return 2;}break;}
                size_t size=(size_t)(newline-(const uint8_t*)pending.bytes);if(size>1048576){fprintf(stderr,"display list exceeds 1MiB\n");return 2;}
                @autoreleasepool {
                    @try {NSError *error=nil;NSData *line=[pending subdataWithRange:NSMakeRange(0,size)];NSDictionary *request=[NSJSONSerialization JSONObjectWithData:line options:0 error:&error];if(error)invalid(@"invalid JSON display list");NSData *frame=render(request);if(!writeAll(frame.bytes,frame.length))return 2;}
                    @catch(NSException *error){fprintf(stderr,"renderer: %s\n",error.reason.UTF8String);return 2;}
                }
                [pending replaceBytesInRange:NSMakeRange(0,size+1) withBytes:NULL length:0];
            }
        }
    }
}
